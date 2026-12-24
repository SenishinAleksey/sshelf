//! SFTP version 3 packets (draft-ietf-secsh-filexfer-02) and the OpenSSH
//! extensions in use. Whatever the server sends is untrusted: bad input is an
//! error, never a panic or a large allocation.

use crate::util::cut_reason;
use std::io::{self, Read};

/// The longest packet accepted from the server, without its length prefix.
pub const MAX_PACKET: u32 = 256 * 1024;

const VERSION: u32 = 3;

// Requests.
const INIT: u8 = 1;
const OPEN: u8 = 3;
const CLOSE: u8 = 4;
const READ: u8 = 5;
const WRITE: u8 = 6;
const LSTAT: u8 = 7;
const SETSTAT: u8 = 9;
const FSETSTAT: u8 = 10;
const OPENDIR: u8 = 11;
const READDIR: u8 = 12;
const REMOVE: u8 = 13;
const MKDIR: u8 = 14;
const RMDIR: u8 = 15;
const REALPATH: u8 = 16;
const STAT: u8 = 17;
const RENAME: u8 = 18;
const EXTENDED: u8 = 200;

// Replies.
const SERVER_VERSION: u8 = 2;
const STATUS: u8 = 101;
const HANDLE: u8 = 102;
const DATA: u8 = 103;
const NAME: u8 = 104;
const ATTRS: u8 = 105;
const EXTENDED_REPLY: u8 = 201;

// Which fields of `Attrs` are present.
const ATTR_SIZE: u32 = 0x1;
const ATTR_UIDGID: u32 = 0x2;
const ATTR_PERMISSIONS: u32 = 0x4;
const ATTR_ACMODTIME: u32 = 0x8;
const ATTR_EXTENDED: u32 = 0x8000_0000;

// Flags of `Request::Open`.
pub const OPEN_READ: u32 = 0x1;
pub const OPEN_WRITE: u32 = 0x2;
pub const OPEN_CREAT: u32 = 0x8;
/// Fail if the name is taken.
pub const OPEN_EXCL: u32 = 0x20;

// Codes of `Response::Status`.
pub const OK: u32 = 0;
pub const EOF: u32 = 1;
pub const NO_SUCH_FILE: u32 = 2;
pub const PERMISSION_DENIED: u32 = 3;
pub const FAILURE: u32 = 4;
pub const NO_CONNECTION: u32 = 6;
pub const CONNECTION_LOST: u32 = 7;

/// File attributes; a server may leave any of them out.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Attrs {
    pub size: Option<u64>,
    /// Numeric user and group.
    pub owner: Option<(u32, u32)>,
    /// Permission bits together with the file type.
    pub mode: Option<u32>,
    /// Access and modification time, in seconds since the Unix epoch.
    pub times: Option<(u32, u32)>,
}

#[derive(Clone, Copy, Debug)]
pub enum Request<'a> {
    Init,
    RealPath(&'a [u8]),
    OpenDir(&'a [u8]),
    ReadDir(&'a [u8]),
    Close(&'a [u8]),
    Stat(&'a [u8]),
    LStat(&'a [u8]),
    SetStat(&'a [u8], &'a Attrs),
    /// `SetStat` for an open file, by handle.
    FSetStat(&'a [u8], &'a Attrs),
    Open {
        path: &'a [u8],
        flags: u32,
        attrs: &'a Attrs,
    },
    Read {
        handle: &'a [u8],
        offset: u64,
        len: u32,
    },
    Write {
        handle: &'a [u8],
        offset: u64,
        data: &'a [u8],
    },
    MkDir(&'a [u8], &'a Attrs),
    RmDir(&'a [u8]),
    Remove(&'a [u8]),
    /// From, to. Fails if the destination exists.
    Rename(&'a [u8], &'a [u8]),
    /// From, to. Replaces the destination; an OpenSSH extension.
    PosixRename(&'a [u8], &'a [u8]),
    /// The `limits@openssh.com` extension.
    Limits,
}

impl Request<'_> {
    /// The whole packet, length prefix included. `Init` carries no id.
    pub fn encode(&self, id: u32) -> Vec<u8> {
        let kind = match self {
            Request::Init => INIT,
            Request::RealPath(_) => REALPATH,
            Request::OpenDir(_) => OPENDIR,
            Request::ReadDir(_) => READDIR,
            Request::Close(_) => CLOSE,
            Request::Stat(_) => STAT,
            Request::LStat(_) => LSTAT,
            Request::SetStat(..) => SETSTAT,
            Request::FSetStat(..) => FSETSTAT,
            Request::Open { .. } => OPEN,
            Request::Read { .. } => READ,
            Request::Write { .. } => WRITE,
            Request::MkDir(..) => MKDIR,
            Request::RmDir(_) => RMDIR,
            Request::Remove(_) => REMOVE,
            Request::Rename(..) => RENAME,
            Request::PosixRename(..) | Request::Limits => EXTENDED,
        };
        // The length is filled in at the end.
        let mut p = vec![0, 0, 0, 0, kind];
        put_u32(
            &mut p,
            if matches!(self, Request::Init) {
                VERSION
            } else {
                id
            },
        );
        match *self {
            Request::Init => {}
            Request::RealPath(s)
            | Request::OpenDir(s)
            | Request::ReadDir(s)
            | Request::Close(s)
            | Request::Stat(s)
            | Request::LStat(s)
            | Request::RmDir(s)
            | Request::Remove(s) => put_string(&mut p, s),
            Request::SetStat(target, attrs)
            | Request::FSetStat(target, attrs)
            | Request::MkDir(target, attrs) => {
                put_string(&mut p, target);
                put_attrs(&mut p, attrs);
            }
            Request::Open { path, flags, attrs } => {
                put_string(&mut p, path);
                put_u32(&mut p, flags);
                put_attrs(&mut p, attrs);
            }
            Request::Read {
                handle,
                offset,
                len,
            } => {
                put_string(&mut p, handle);
                put_u64(&mut p, offset);
                put_u32(&mut p, len);
            }
            Request::Write {
                handle,
                offset,
                data,
            } => {
                put_string(&mut p, handle);
                put_u64(&mut p, offset);
                put_string(&mut p, data);
            }
            Request::Rename(from, to) => {
                put_string(&mut p, from);
                put_string(&mut p, to);
            }
            Request::PosixRename(from, to) => {
                put_string(&mut p, b"posix-rename@openssh.com");
                put_string(&mut p, from);
                put_string(&mut p, to);
            }
            Request::Limits => put_string(&mut p, b"limits@openssh.com"),
        }
        let len = p.len() as u32 - 4;
        p[..4].copy_from_slice(&len.to_be_bytes());
        p
    }
}

fn put_u32(p: &mut Vec<u8>, v: u32) {
    p.extend_from_slice(&v.to_be_bytes());
}

fn put_u64(p: &mut Vec<u8>, v: u64) {
    p.extend_from_slice(&v.to_be_bytes());
}

fn put_string(p: &mut Vec<u8>, s: &[u8]) {
    put_u32(p, s.len() as u32);
    p.extend_from_slice(s);
}

fn put_attrs(p: &mut Vec<u8>, a: &Attrs) {
    let flags = [
        (a.size.is_some(), ATTR_SIZE),
        (a.owner.is_some(), ATTR_UIDGID),
        (a.mode.is_some(), ATTR_PERMISSIONS),
        (a.times.is_some(), ATTR_ACMODTIME),
    ]
    .into_iter()
    .filter_map(|(present, flag)| present.then_some(flag))
    .fold(0, |all, flag| all | flag);
    put_u32(p, flags);
    if let Some(size) = a.size {
        put_u64(p, size);
    }
    if let Some((uid, gid)) = a.owner {
        put_u32(p, uid);
        put_u32(p, gid);
    }
    if let Some(mode) = a.mode {
        put_u32(p, mode);
    }
    if let Some((atime, mtime)) = a.times {
        put_u32(p, atime);
        put_u32(p, mtime);
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Response {
    Version {
        version: u32,
        /// Name and data.
        extensions: Vec<(Vec<u8>, Vec<u8>)>,
    },
    Status {
        code: u32,
        message: String,
    },
    Handle(Vec<u8>),
    Data(Vec<u8>),
    /// File names with their attributes.
    Names(Vec<(Vec<u8>, Attrs)>),
    Attrs(Attrs),
    /// The body of an extended reply, after the id.
    Extended(Vec<u8>),
}

#[derive(Debug)]
pub enum ProtoError {
    /// The stream ended, between packets or inside one.
    Eof,
    /// Longer than `MAX_PACKET`; most likely not SFTP at all. `head` holds the
    /// four bytes read as the length.
    TooLong {
        head: [u8; 4],
    },
    Malformed,
    Io(io::Error),
}

impl From<io::Error> for ProtoError {
    fn from(e: io::Error) -> ProtoError {
        match e.kind() {
            io::ErrorKind::UnexpectedEof => ProtoError::Eof,
            _ => ProtoError::Io(e),
        }
    }
}

/// Reads one packet and returns its request id (0 for `Version`, which has none).
pub fn read_response(r: &mut dyn Read) -> Result<(u32, Response), ProtoError> {
    let mut head = [0; 4];
    r.read_exact(&mut head)?;
    let len = u32::from_be_bytes(head);
    if len > MAX_PACKET {
        return Err(ProtoError::TooLong { head });
    }
    let mut packet = vec![0; len as usize];
    r.read_exact(&mut packet)?;
    parse(&packet)
}

/// Parses a packet without its length prefix. Bytes left over are ignored.
fn parse(packet: &[u8]) -> Result<(u32, Response), ProtoError> {
    let mut body = Body(packet);
    let [kind] = body.array()?;
    if kind == SERVER_VERSION {
        let version = body.u32()?;
        let mut extensions = Vec::new();
        while !body.0.is_empty() {
            extensions.push((body.string()?.to_vec(), body.string()?.to_vec()));
        }
        let response = Response::Version {
            version,
            extensions,
        };
        return Ok((0, response));
    }
    let id = body.u32()?;
    let response = match kind {
        STATUS => {
            let code = body.u32()?;
            // Some old servers send the code alone.
            let message = if body.0.is_empty() {
                String::new()
            } else {
                cut_reason(&String::from_utf8_lossy(body.string()?)).to_string()
            };
            Response::Status { code, message }
        }
        HANDLE => Response::Handle(body.string()?.to_vec()),
        DATA => Response::Data(body.string()?.to_vec()),
        NAME => {
            // The count is not trusted to size anything: a false one runs out of body.
            let count = body.u32()?;
            let mut names = Vec::new();
            for _ in 0..count {
                let name = body.string()?.to_vec();
                body.string()?; // longname, an `ls -l` line
                names.push((name, body.attrs()?));
            }
            Response::Names(names)
        }
        ATTRS => Response::Attrs(body.attrs()?),
        EXTENDED_REPLY => Response::Extended(body.0.to_vec()),
        _ => return Err(ProtoError::Malformed),
    };
    Ok((id, response))
}

/// The unread part of a packet. Running out of it means the packet is malformed.
struct Body<'a>(&'a [u8]);

impl<'a> Body<'a> {
    fn array<const N: usize>(&mut self) -> Result<[u8; N], ProtoError> {
        let (head, rest) = self.0.split_first_chunk().ok_or(ProtoError::Malformed)?;
        self.0 = rest;
        Ok(*head)
    }

    fn u32(&mut self) -> Result<u32, ProtoError> {
        self.array().map(u32::from_be_bytes)
    }

    fn u64(&mut self) -> Result<u64, ProtoError> {
        self.array().map(u64::from_be_bytes)
    }

    fn string(&mut self) -> Result<&'a [u8], ProtoError> {
        let len = self.u32()? as usize;
        let (s, rest) = self.0.split_at_checked(len).ok_or(ProtoError::Malformed)?;
        self.0 = rest;
        Ok(s)
    }

    fn attrs(&mut self) -> Result<Attrs, ProtoError> {
        let flags = self.u32()?;
        let mut a = Attrs::default();
        if flags & ATTR_SIZE != 0 {
            a.size = Some(self.u64()?);
        }
        if flags & ATTR_UIDGID != 0 {
            a.owner = Some((self.u32()?, self.u32()?));
        }
        if flags & ATTR_PERMISSIONS != 0 {
            a.mode = Some(self.u32()?);
        }
        if flags & ATTR_ACMODTIME != 0 {
            a.times = Some((self.u32()?, self.u32()?));
        }
        if flags & ATTR_EXTENDED != 0 {
            for _ in 0..self.u32()? {
                self.string()?;
                self.string()?;
            }
        }
        Ok(a)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A packet as the server sends it: length, type, body.
    fn packet(kind: u8, body: &[u8]) -> Vec<u8> {
        let mut p = (body.len() as u32 + 1).to_be_bytes().to_vec();
        p.push(kind);
        p.extend_from_slice(body);
        p
    }

    fn int(v: u32) -> Vec<u8> {
        v.to_be_bytes().to_vec()
    }

    fn long(v: u64) -> Vec<u8> {
        v.to_be_bytes().to_vec()
    }

    fn string(s: &[u8]) -> Vec<u8> {
        [int(s.len() as u32), s.to_vec()].concat()
    }

    fn read(bytes: &[u8]) -> Result<(u32, Response), ProtoError> {
        read_response(&mut &bytes[..])
    }

    /// ATTRS with every flag set and two extended attributes.
    fn full_attrs() -> Vec<u8> {
        [
            int(0x8000_000f),
            long(1 << 40),
            int(1000),
            int(100),
            int(0o100_644),
            int(11),
            int(22),
            int(2),
            string(b"a@example"),
            string(b"1"),
            string(b"b@example"),
            string(b""),
        ]
        .concat()
    }

    fn parsed_full_attrs() -> Attrs {
        Attrs {
            size: Some(1 << 40),
            owner: Some((1000, 100)),
            mode: Some(0o100_644),
            times: Some((11, 22)),
        }
    }

    fn name_packet() -> Vec<u8> {
        let body = [
            int(7),
            int(2),
            string(b"one"),
            string(b"-rw-r--r-- one"),
            full_attrs(),
            string(b"\xfftwo"),
            string(b""),
            int(0),
        ]
        .concat();
        packet(104, &body)
    }

    #[test]
    fn init_bytes() {
        assert_eq!(Request::Init.encode(0), [0, 0, 0, 5, 1, 0, 0, 0, 3]);
    }

    #[test]
    fn requests_encode() {
        let attrs = Attrs {
            mode: Some(0o600),
            ..Attrs::default()
        };
        let mode = [int(4), int(0o600)].concat();
        let all = parsed_full_attrs();
        let all_bytes = [
            int(0xf),
            long(1 << 40),
            int(1000),
            int(100),
            int(0o100_644),
            int(11),
            int(22),
        ]
        .concat();
        let p = string(b"p");
        let no_attrs = Attrs::default();
        let cases: Vec<(Request<'_>, u8, Vec<u8>)> = vec![
            (Request::RealPath(b"p"), 16, p.clone()),
            (Request::OpenDir(b"p"), 11, p.clone()),
            (Request::ReadDir(b"p"), 12, p.clone()),
            (Request::Close(b"p"), 4, p.clone()),
            (Request::Stat(b"p"), 17, p.clone()),
            (Request::LStat(b"p"), 7, p.clone()),
            (
                Request::SetStat(b"p", &all),
                9,
                [p.clone(), all_bytes.clone()].concat(),
            ),
            (
                Request::FSetStat(b"p", &all),
                10,
                [p.clone(), all_bytes].concat(),
            ),
            (
                Request::Open {
                    path: b"p",
                    flags: 0x2a,
                    attrs: &attrs,
                },
                3,
                [p.clone(), int(0x2a), mode.clone()].concat(),
            ),
            (
                Request::Read {
                    handle: b"p",
                    offset: 1 << 33,
                    len: 32768,
                },
                5,
                [p.clone(), long(1 << 33), int(32768)].concat(),
            ),
            (
                Request::Write {
                    handle: b"p",
                    offset: 5,
                    data: b"abc",
                },
                6,
                [p.clone(), long(5), string(b"abc")].concat(),
            ),
            (
                Request::MkDir(b"p", &no_attrs),
                14,
                [p.clone(), int(0)].concat(),
            ),
            (Request::RmDir(b"p"), 15, p.clone()),
            (Request::Remove(b"p"), 13, p.clone()),
            (
                Request::Rename(b"from", b"to"),
                18,
                [string(b"from"), string(b"to")].concat(),
            ),
            (
                Request::PosixRename(b"from", b"to"),
                200,
                [
                    string(b"posix-rename@openssh.com"),
                    string(b"from"),
                    string(b"to"),
                ]
                .concat(),
            ),
            (Request::Limits, 200, string(b"limits@openssh.com")),
        ];
        for (request, kind, body) in cases {
            let expected = packet(kind, &[int(9), body].concat());
            assert_eq!(request.encode(9), expected, "type {kind}");
        }
    }

    #[test]
    fn parses_openssh_version() {
        let body = [int(3), string(b"posix-rename@openssh.com"), string(b"1")].concat();
        let (id, response) = read(&packet(2, &body)).unwrap();
        assert_eq!(id, 0);
        assert_eq!(
            response,
            Response::Version {
                version: 3,
                extensions: vec![(b"posix-rename@openssh.com".to_vec(), b"1".to_vec())],
            }
        );
    }

    #[test]
    fn status_and_attrs() {
        let body = [int(5), int(2), string(b"No such file"), string(b"")].concat();
        let (id, response) = read(&packet(101, &body)).unwrap();
        assert_eq!(id, 5);
        assert_eq!(
            response,
            Response::Status {
                code: 2,
                message: "No such file".into()
            }
        );

        let body = [int(6), full_attrs()].concat();
        let (id, response) = read(&packet(105, &body)).unwrap();
        assert_eq!(id, 6);
        assert_eq!(response, Response::Attrs(parsed_full_attrs()));
    }

    #[test]
    fn long_status_is_cut_between_characters() {
        // The last one is not UTF-8.
        for text in ["x".repeat(250_000), "ж".repeat(1001), "€".repeat(1000)]
            .map(String::into_bytes)
            .into_iter()
            .chain([vec![0xff; 2000]])
        {
            let body = [int(5), int(4), string(&text), string(b"")].concat();
            let (_, response) = read(&packet(101, &body)).unwrap();
            let Response::Status { message, .. } = response else {
                panic!("{response:?}");
            };
            assert_eq!(message.chars().count(), 1000);
            assert!(String::from_utf8_lossy(&text).starts_with(&message));
        }
    }

    #[test]
    fn status_without_message() {
        let (_, response) = read(&packet(101, &[int(1), int(4)].concat())).unwrap();
        assert_eq!(
            response,
            Response::Status {
                code: 4,
                message: String::new()
            }
        );
    }

    #[test]
    fn handle_data_names_extended() {
        let body = [int(1), string(b"\0h")].concat();
        assert_eq!(
            read(&packet(102, &body)).unwrap().1,
            Response::Handle(b"\0h".to_vec())
        );
        let body = [int(1), string(b"data"), b"trailing".to_vec()].concat();
        assert_eq!(
            read(&packet(103, &body)).unwrap().1,
            Response::Data(b"data".to_vec())
        );
        assert_eq!(
            read(&name_packet()).unwrap(),
            (
                7,
                Response::Names(vec![
                    (b"one".to_vec(), parsed_full_attrs()),
                    (b"\xfftwo".to_vec(), Attrs::default()),
                ])
            )
        );
        let body = [int(1), long(262_144)].concat();
        assert_eq!(
            read(&packet(201, &body)).unwrap().1,
            Response::Extended(long(262_144))
        );
    }

    #[test]
    fn reads_one_packet_at_a_time() {
        let stream = [name_packet(), packet(102, &[int(8), string(b"h")].concat())].concat();
        let mut r = &stream[..];
        assert_eq!(read_response(&mut r).unwrap().0, 7);
        assert_eq!(read_response(&mut r).unwrap().0, 8);
        assert!(matches!(read_response(&mut r), Err(ProtoError::Eof)));
    }

    #[test]
    fn truncated_is_error() {
        let whole = name_packet();
        // The stream ends early.
        for end in 0..whole.len() {
            assert!(
                matches!(read(&whole[..end]), Err(ProtoError::Eof)),
                "prefix of {end} bytes"
            );
        }
        // The stream is fine, but the body is shorter than its fields claim.
        for end in 0..whole.len() - 4 {
            let mut cut = (end as u32).to_be_bytes().to_vec();
            cut.extend_from_slice(&whole[4..4 + end]);
            assert!(
                matches!(read(&cut), Err(ProtoError::Malformed)),
                "body of {end} bytes"
            );
        }
    }

    #[test]
    fn bogus_count_is_malformed() {
        let huge = int(u32::MAX);
        for bytes in [
            packet(104, &[int(1), huge.clone()].concat()),
            packet(105, &[int(1), int(0x8000_0000), huge.clone()].concat()),
            packet(103, &[int(1), huge].concat()),
        ] {
            assert!(matches!(read(&bytes), Err(ProtoError::Malformed)));
        }
    }

    #[test]
    fn unknown_type_is_malformed() {
        assert!(matches!(
            read(&packet(99, &int(1))),
            Err(ProtoError::Malformed)
        ));
    }

    #[test]
    fn text_instead_of_packet() {
        assert!(matches!(
            read(b"Welcome!"),
            Err(ProtoError::TooLong { head }) if head == *b"Welc"
        ));
    }

    #[test]
    fn length_limit() {
        let over = (MAX_PACKET + 1).to_be_bytes();
        assert!(matches!(read(&over), Err(ProtoError::TooLong { .. })));
        // The limit itself is allowed; here the body never arrives.
        assert!(matches!(
            read(&MAX_PACKET.to_be_bytes()),
            Err(ProtoError::Eof)
        ));
    }

    #[test]
    fn io_errors_are_passed_on() {
        struct Broken;
        impl std::io::Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
        }
        assert!(matches!(
            read_response(&mut Broken),
            Err(ProtoError::Io(e)) if e.kind() == std::io::ErrorKind::BrokenPipe
        ));
    }
}
