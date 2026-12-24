//! `Fs` over an SFTP connection.
//!
//! Transfers keep many requests in flight, because one at a time would cost a
//! round trip per block. Nobody reads the replies while a request is being
//! written, so both sides could end up blocked on full pipes. That cannot happen
//! while the traffic in one direction fits into the pipe: at most `WINDOW`
//! requests are in flight, and in every pipeline one direction is tiny. READ
//! requests (about 30 bytes, `MAX_HANDLE` bounds them) all fit even if the server
//! reads none, so sending them never blocks; the replies to WRITE and STAT
//! (about 40 bytes) all fit even if we read none, so the server never blocks and
//! keeps taking requests.

use super::proto::{self, Attrs, ProtoError, Request, Response};
use crate::files::fs::{Entry, FileWriter, Fs, FsError, Kind, Meta, WriteHow};
use crate::files::path::{FsPath, valid_name};
use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Read, Write};

/// The most requests in flight.
const WINDOW: usize = 64;
/// How many READs a transfer starts with. Every reply allows one more, up to
/// `WINDOW`, so small files do not cost 64 requests each.
const FIRST_WINDOW: usize = 4;
/// Bytes per READ or WRITE; what every server supports.
const BLOCK: u32 = 32 * 1024;
/// The protocol's limit on the length of a handle.
const MAX_HANDLE: usize = 256;
/// How much of a text that is not SFTP goes into the error.
const MAX_BANNER: usize = 200;
/// A server could go on listing a folder for ever, until the memory is full.
const MAX_ENTRIES: usize = 1_000_000;

pub struct Client {
    r: BufReader<Box<dyn Read + Send>>,
    w: Box<dyn Write + Send>,
    next_id: u32,
    /// Why the connection is unusable. Once set, nothing is sent or read: what
    /// is left in the stream may answer some earlier request.
    dead: Option<String>,
    /// The server can rename over an existing file.
    posix_rename: bool,
    read_len: u32,
    write_len: u32,
    /// How many entries a folder may have.
    max_entries: usize,
}

impl Client {
    /// Shakes hands with the server at the other end of the streams.
    pub fn new(r: Box<dyn Read + Send>, w: Box<dyn Write + Send>) -> Result<Client, FsError> {
        let mut c = Client {
            r: BufReader::new(r),
            w,
            next_id: 1,
            dead: None,
            posix_rename: false,
            read_len: BLOCK,
            write_len: BLOCK,
            max_entries: MAX_ENTRIES,
        };
        c.transmit(&Request::Init.encode(0))?;
        let extensions = match proto::read_response(&mut c.r) {
            Ok((
                _,
                Response::Version {
                    version: 3,
                    extensions,
                },
            )) => extensions,
            Ok((_, Response::Version { version, .. })) => {
                return Err(FsError::Other(format!(
                    "the server speaks SFTP version {version}, not 3"
                )));
            }
            Ok(_) => return Err(c.unexpected()),
            Err(ProtoError::TooLong { head }) => {
                let text = banner(&mut c.r, head);
                return Err(FsError::Other(format!(
                    "the server sent text instead of SFTP: {text}"
                )));
            }
            Err(e) => return Err(c.broken(e)),
        };
        let has = |name: &[u8]| extensions.iter().any(|(n, v)| n == name && v == b"1");
        c.posix_rename = has(b"posix-rename@openssh.com");
        if has(b"limits@openssh.com") {
            c.ask_limits()?;
        }
        Ok(c)
    }

    fn ask_limits(&mut self) -> Result<(), FsError> {
        let body = match self.call(&Request::Limits)? {
            Response::Extended(body) => body,
            // Announced but refused: keep the defaults.
            Response::Status { .. } => return Ok(()),
            _ => return Err(self.unexpected()),
        };
        // Packet, read, write, open handles.
        let ([_, read, write, _], _) = body.as_chunks::<8>() else {
            return Err(self.unexpected());
        };
        let lower = |limit: &[u8; 8]| match u64::from_be_bytes(*limit) {
            0 => BLOCK, // no limit stated
            n => n.min(BLOCK.into()) as u32,
        };
        self.read_len = lower(read);
        self.write_len = lower(write);
        Ok(())
    }

    /// Gives up on the connection.
    fn die(&mut self, why: String) -> FsError {
        self.dead = Some(why.clone());
        FsError::Disconnected(why)
    }

    fn unexpected(&mut self) -> FsError {
        self.die("unexpected reply from the SFTP server".into())
    }

    fn broken(&mut self, e: ProtoError) -> FsError {
        match e {
            ProtoError::Eof => self.die("the connection was closed".into()),
            ProtoError::Io(e) => self.die(e.to_string()),
            ProtoError::TooLong { .. } | ProtoError::Malformed => self.unexpected(),
        }
    }

    fn alive(&self) -> Result<(), FsError> {
        match &self.dead {
            Some(why) => Err(FsError::Disconnected(why.clone())),
            None => Ok(()),
        }
    }

    fn transmit(&mut self, packet: &[u8]) -> Result<(), FsError> {
        self.alive()?;
        self.w
            .write_all(packet)
            .and_then(|()| self.w.flush())
            .map_err(|e| self.die(e.to_string()))
    }

    /// Sends a request and returns its id.
    fn send(&mut self, request: &Request<'_>) -> Result<u32, FsError> {
        let id = self.next_id;
        self.next_id = id.wrapping_add(1);
        self.transmit(&request.encode(id))?;
        Ok(id)
    }

    fn receive(&mut self) -> Result<(u32, Response), FsError> {
        self.alive()?;
        proto::read_response(&mut self.r).map_err(|e| self.broken(e))
    }

    /// Receives the reply to one of the `pending` requests and takes it off the list.
    fn receive_for<T>(
        &mut self,
        pending: &mut VecDeque<(u32, T)>,
    ) -> Result<(T, Response), FsError> {
        let (id, response) = self.receive()?;
        let at = pending.iter().position(|(i, _)| *i == id);
        match at.and_then(|at| pending.remove(at)) {
            Some((_, what)) => Ok((what, response)),
            None => Err(self.unexpected()),
        }
    }

    /// One request, one reply. Nothing else may be in flight.
    fn call(&mut self, request: &Request<'_>) -> Result<Response, FsError> {
        let mut pending = VecDeque::from([(self.send(request)?, ())]);
        Ok(self.receive_for(&mut pending)?.1)
    }

    /// The error in a reply that is not the one hoped for.
    fn refusal(&mut self, response: Response) -> FsError {
        let Response::Status { code, message } = response else {
            return self.unexpected();
        };
        let message = match message.is_empty() {
            true => format!("SFTP error {code}"),
            false => message,
        };
        match code {
            proto::OK => self.unexpected(),
            proto::NO_SUCH_FILE => FsError::NotFound,
            proto::PERMISSION_DENIED => FsError::Denied,
            proto::NO_CONNECTION | proto::CONNECTION_LOST => self.die(message),
            _ => FsError::Other(message),
        }
    }

    /// `refusal` to create `p`. Version 3 has no status for a name that is taken,
    /// only a general failure.
    fn refusal_to_create(&mut self, p: &FsPath, response: Response) -> FsError {
        let general = matches!(
            response,
            Response::Status {
                code: proto::FAILURE,
                ..
            }
        );
        let e = self.refusal(response);
        if !general {
            return e;
        }
        match self.lstat(p) {
            Ok(_) => FsError::Exists,
            Err(gone @ FsError::Disconnected(_)) => gone,
            Err(_) => e,
        }
    }

    fn expect_ok(&mut self, response: Response) -> Result<(), FsError> {
        match response {
            Response::Status {
                code: proto::OK, ..
            } => Ok(()),
            other => Err(self.refusal(other)),
        }
    }

    /// A request answered with a bare status.
    fn run(&mut self, request: &Request<'_>) -> Result<(), FsError> {
        let response = self.call(request)?;
        self.expect_ok(response)
    }

    fn attrs(&mut self, request: &Request<'_>) -> Result<Meta, FsError> {
        match self.call(request)? {
            Response::Attrs(a) => Ok(meta(&a)),
            other => Err(self.refusal(other)),
        }
    }

    fn expect_handle(&mut self, response: Response) -> Result<Vec<u8>, FsError> {
        match response {
            Response::Handle(h) if h.len() <= MAX_HANDLE => Ok(h),
            other => Err(self.refusal(other)),
        }
    }

    /// Ends an abandoned transfer: takes the replies still on their way, so that
    /// the next request gets its own, and closes the file.
    fn abandon(&mut self, mut pending: VecDeque<(u32, ())>, handle: &[u8]) {
        while !pending.is_empty() {
            if self.receive_for(&mut pending).is_err() {
                return;
            }
        }
        let _ = self.run(&Request::Close(handle));
    }

    /// Everything in an open folder, with `target` not filled in.
    fn read_dir(&mut self, handle: &[u8]) -> Result<Vec<Entry>, FsError> {
        let mut entries = Vec::new();
        let mut received = 0;
        loop {
            match self.call(&Request::ReadDir(handle))? {
                Response::Names(names) if !names.is_empty() => {
                    received += names.len();
                    if received > self.max_entries {
                        return Err(FsError::Other(format!(
                            "the folder has more than {} entries",
                            self.max_entries
                        )));
                    }
                    // A name such as `../x` would lead a copy out of its folder.
                    let good = names.into_iter().filter(|(name, _)| valid_name(name));
                    entries.extend(good.map(|(name, attrs)| Entry {
                        name,
                        meta: meta(&attrs),
                        target: None,
                    }));
                }
                Response::Names(_)
                | Response::Status {
                    code: proto::EOF, ..
                } => return Ok(entries),
                other => return Err(self.refusal(other)),
            }
        }
    }

    fn resolve_links(&mut self, folder: &FsPath, entries: &mut [Entry]) -> Result<(), FsError> {
        let links = entries.iter().enumerate();
        let links: Vec<usize> = links
            .filter(|(_, e)| e.meta.kind == Kind::Symlink)
            .map(|(i, _)| i)
            .collect();
        let mut links = links.into_iter();
        let mut pending = VecDeque::new();
        loop {
            while pending.len() < WINDOW
                && let Some(i) = links.next()
            {
                let path = folder.join(&entries[i].name);
                pending.push_back((self.send(&Request::Stat(&path.0))?, i));
            }
            if pending.is_empty() {
                return Ok(());
            }
            let (i, response) = self.receive_for(&mut pending)?;
            entries[i].target = match response {
                Response::Attrs(a) => Some(meta(&a).kind),
                other => match self.refusal(other) {
                    gone @ FsError::Disconnected(_) => return Err(gone),
                    _ => None,
                },
            };
        }
    }
}

/// The start of what the server says instead of SFTP, usually printed by a shell
/// startup file. Stops as soon as there is a line to show: waiting for more could
/// take forever.
fn banner(r: &mut impl BufRead, head: [u8; 4]) -> String {
    let mut text = Vec::new();
    for byte in head.into_iter().map(Ok).chain(r.bytes()) {
        // A zero is not text but the start of the first packet.
        let Ok(byte @ 1..) = byte else { break };
        text.push(byte);
        if text.len() == MAX_BANNER || byte == b'\n' && !text.trim_ascii().is_empty() {
            break;
        }
    }
    String::from_utf8_lossy(text.trim_ascii()).into_owned()
}

fn meta(a: &Attrs) -> Meta {
    Meta {
        kind: match a.mode.map(|m| m & 0o170_000) {
            Some(0o100_000) => Kind::File,
            Some(0o040_000) => Kind::Dir,
            Some(0o120_000) => Kind::Symlink,
            _ => Kind::Other,
        },
        size: a.size.unwrap_or(0),
        mtime: a.times.map(|(_, mtime)| mtime.into()),
        mode: a.mode.map(|m| m & 0o7777),
        owner: a.owner,
    }
}

fn mode_only(mode: Option<u32>) -> Attrs {
    Attrs {
        mode,
        ..Attrs::default()
    }
}

/// One block of the file, asked for and perhaps received.
struct Block {
    offset: u64,
    data: Vec<u8>,
    /// The READ in flight for the rest of the block.
    waiting: Option<u32>,
    /// Nothing follows `data`: the file ends here, or cannot be read further.
    end: Option<Result<(), FsError>>,
}

struct Reader<'a> {
    c: &'a mut Client,
    handle: Vec<u8>,
    /// In file order; the replies may come in any.
    blocks: VecDeque<Block>,
    next_offset: u64,
    window: usize,
    /// Some block has an `end`: asking for more is pointless.
    end_seen: bool,
    /// The block being handed out.
    current: Vec<u8>,
    taken: usize,
    /// What comes after `current`, if it is the last one.
    end: Option<Result<(), FsError>>,
}

impl Reader<'_> {
    fn request_more(&mut self) -> Result<(), FsError> {
        while !self.end_seen && self.blocks.len() < self.window {
            let offset = self.next_offset;
            let id = self.c.send(&Request::Read {
                handle: &self.handle,
                offset,
                len: self.c.read_len,
            })?;
            self.blocks.push_back(Block {
                offset,
                data: Vec::new(),
                waiting: Some(id),
                end: None,
            });
            self.next_offset += u64::from(self.c.read_len);
        }
        Ok(())
    }

    fn receive(&mut self) -> Result<(), FsError> {
        let (id, response) = self.c.receive()?;
        let block = self.blocks.iter_mut().find(|b| b.waiting == Some(id));
        let Some(block) = block else {
            return Err(self.c.unexpected());
        };
        block.waiting = None;
        match response {
            Response::Data(data) => {
                let wanted = self.c.read_len as usize - block.data.len();
                // An empty reply is no end of file and would be asked for forever.
                if data.is_empty() || data.len() > wanted {
                    return Err(self.c.unexpected());
                }
                let short = data.len() < wanted;
                if block.data.is_empty() {
                    block.data = data;
                } else {
                    block.data.extend_from_slice(&data);
                }
                if short {
                    block.waiting = Some(self.c.send(&Request::Read {
                        handle: &self.handle,
                        offset: block.offset + block.data.len() as u64,
                        len: self.c.read_len - block.data.len() as u32,
                    })?);
                }
                self.window = WINDOW.min(self.window + 1);
            }
            Response::Status {
                code: proto::EOF, ..
            } => {
                block.end = Some(Ok(()));
                self.end_seen = true;
            }
            other => {
                block.end = Some(Err(self.c.refusal(other)));
                self.end_seen = true;
            }
        }
        Ok(())
    }
}

impl Read for Reader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // A protocol error leaves a block half filled; it must not pass for a
        // complete one when the caller reads on.
        self.c.alive()?;
        loop {
            let left = &self.current[self.taken..];
            if !left.is_empty() {
                let n = left.len().min(buf.len());
                buf[..n].copy_from_slice(&left[..n]);
                self.taken += n;
                return Ok(n);
            }
            if let Some(end) = &self.end {
                return Ok(end.clone().map(|()| 0)?);
            }
            self.request_more()?;
            if let Some(block) = self.blocks.pop_front_if(|b| b.waiting.is_none()) {
                self.current = block.data;
                self.taken = 0;
                self.end = block.end;
            } else {
                self.receive()?;
            }
        }
    }
}

impl Drop for Reader<'_> {
    fn drop(&mut self) {
        let waiting = self.blocks.iter().filter_map(|b| b.waiting);
        let pending = waiting.map(|id| (id, ())).collect();
        self.c.abandon(pending, &self.handle);
    }
}

struct Writer<'a> {
    c: &'a mut Client,
    /// `None` once closed.
    handle: Option<Vec<u8>>,
    /// Where `buf` goes in the file.
    offset: u64,
    buf: Vec<u8>,
    pending: VecDeque<(u32, ())>,
    /// The first failure; the file is incomplete, so nothing more is written.
    failed: Option<FsError>,
    /// Whether there may be old contents after the new ones.
    overwrite: bool,
}

impl Writer<'_> {
    fn check(&self) -> Result<(), FsError> {
        self.failed.clone().map_or(Ok(()), Err)
    }

    /// Takes one reply.
    fn receive(&mut self) -> Result<(), FsError> {
        let result = self
            .c
            .receive_for(&mut self.pending)
            .and_then(|((), response)| self.c.expect_ok(response));
        if let Err(e) = result {
            self.failed.get_or_insert(e);
        }
        self.check()
    }

    fn send_buf(&mut self) -> Result<(), FsError> {
        while self.pending.len() >= WINDOW {
            self.receive()?;
        }
        let Some(handle) = self.handle.as_ref().filter(|_| !self.buf.is_empty()) else {
            return Ok(());
        };
        let id = self.c.send(&Request::Write {
            handle,
            offset: self.offset,
            data: &self.buf,
        })?;
        self.pending.push_back((id, ()));
        self.offset += self.buf.len() as u64;
        self.buf.clear();
        Ok(())
    }

    /// Sends the rest and waits until the server has written everything.
    fn settle(&mut self) -> Result<(), FsError> {
        self.check()?;
        self.send_buf()?;
        while !self.pending.is_empty() {
            self.receive()?;
        }
        Ok(())
    }
}

impl Write for Writer<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.check()?;
        let block = self.c.write_len as usize;
        if self.buf.len() == block {
            self.send_buf()?;
        }
        let n = buf.len().min(block - self.buf.len());
        self.buf.extend_from_slice(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(self.settle()?)
    }
}

impl FileWriter for Writer<'_> {
    fn finish(mut self: Box<Self>) -> Result<(), FsError> {
        // On failure dropping `self` closes the file.
        self.settle()?;
        if let Some(handle) = self.handle.as_ref().filter(|_| self.overwrite) {
            let attrs = Attrs {
                size: Some(self.offset),
                ..Attrs::default()
            };
            self.c.run(&Request::FSetStat(handle, &attrs))?;
        }
        match self.handle.take() {
            Some(handle) => self.c.run(&Request::Close(&handle)),
            None => Ok(()),
        }
    }
}

impl Drop for Writer<'_> {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            self.c.abandon(std::mem::take(&mut self.pending), &handle);
        }
    }
}

impl Fs for Client {
    fn realpath(&mut self, p: &FsPath) -> Result<FsPath, FsError> {
        match self.call(&Request::RealPath(&p.0))? {
            Response::Names(names) => match names.into_iter().next() {
                Some((path, _)) if path.starts_with(b"/") && !path.contains(&0) => Ok(FsPath(path)),
                Some(_) => Err(FsError::Other(
                    "the server sent an invalid absolute path".into(),
                )),
                None => Err(self.unexpected()),
            },
            other => Err(self.refusal(other)),
        }
    }

    fn list(&mut self, p: &FsPath) -> Result<Vec<Entry>, FsError> {
        let response = self.call(&Request::OpenDir(&p.0))?;
        let handle = self.expect_handle(response)?;
        let entries = self.read_dir(&handle);
        let closed = self.run(&Request::Close(&handle));
        let mut entries = entries?;
        closed?;
        self.resolve_links(p, &mut entries)?;
        Ok(entries)
    }

    fn stat(&mut self, p: &FsPath) -> Result<Meta, FsError> {
        self.attrs(&Request::Stat(&p.0))
    }

    fn lstat(&mut self, p: &FsPath) -> Result<Meta, FsError> {
        self.attrs(&Request::LStat(&p.0))
    }

    fn mkdir(&mut self, p: &FsPath, mode: Option<u32>) -> Result<(), FsError> {
        match self.call(&Request::MkDir(&p.0, &mode_only(mode)))? {
            Response::Status {
                code: proto::OK, ..
            } => Ok(()),
            other => Err(self.refusal_to_create(p, other)),
        }
    }

    fn rmdir(&mut self, p: &FsPath) -> Result<(), FsError> {
        self.run(&Request::RmDir(&p.0))
    }

    fn remove(&mut self, p: &FsPath) -> Result<(), FsError> {
        self.run(&Request::Remove(&p.0))
    }

    fn rename_new(&mut self, from: &FsPath, to: &FsPath) -> Result<(), FsError> {
        // RENAME must fail if the name is taken, but some servers overwrite.
        match self.lstat(to) {
            Ok(_) => return Err(FsError::Exists),
            Err(FsError::NotFound) => {}
            Err(e) => return Err(e),
        }
        match self.call(&Request::Rename(&from.0, &to.0))? {
            Response::Status {
                code: proto::OK, ..
            } => Ok(()),
            other => Err(self.refusal_to_create(to, other)),
        }
    }

    fn replace(&mut self, from: &FsPath, to: &FsPath) -> Result<bool, FsError> {
        if !self.posix_rename {
            return Ok(false);
        }
        self.run(&Request::PosixRename(&from.0, &to.0))?;
        Ok(true)
    }

    fn set_attrs(
        &mut self,
        p: &FsPath,
        mode: Option<u32>,
        mtime: Option<i64>,
    ) -> Result<(), FsError> {
        let mtime = mtime
            .map(u32::try_from)
            .transpose()
            .map_err(|_| FsError::Other("time out of range".into()))?;
        let attrs = Attrs {
            // The protocol cannot set one time without the other.
            times: mtime.map(|t| (t, t)),
            ..mode_only(mode)
        };
        self.run(&Request::SetStat(&p.0, &attrs))
    }

    fn reader<'a>(&'a mut self, p: &FsPath) -> Result<Box<dyn Read + 'a>, FsError> {
        let response = self.call(&Request::Open {
            path: &p.0,
            flags: proto::OPEN_READ,
            attrs: &Attrs::default(),
        })?;
        let handle = self.expect_handle(response)?;
        Ok(Box::new(Reader {
            c: self,
            handle,
            blocks: VecDeque::new(),
            next_offset: 0,
            window: FIRST_WINDOW,
            end_seen: false,
            current: Vec::new(),
            taken: 0,
            end: None,
        }))
    }

    fn writer<'a>(
        &'a mut self,
        p: &FsPath,
        how: WriteHow,
    ) -> Result<Box<dyn FileWriter + 'a>, FsError> {
        let (how_flag, mode) = match how {
            WriteHow::CreateNew => (proto::OPEN_CREAT | proto::OPEN_EXCL, Some(0o600)),
            // No mode: some servers would apply it to an existing file.
            WriteHow::Overwrite => (0, None),
        };
        let response = self.call(&Request::Open {
            path: &p.0,
            flags: proto::OPEN_WRITE | how_flag,
            attrs: &mode_only(mode),
        })?;
        let handle = match (response, how) {
            (refused @ Response::Status { .. }, WriteHow::CreateNew) => {
                return Err(self.refusal_to_create(p, refused));
            }
            (response, _) => self.expect_handle(response)?,
        };
        Ok(Box::new(Writer {
            c: self,
            handle: Some(handle),
            offset: 0,
            buf: Vec::new(),
            pending: VecDeque::new(),
            failed: None,
            overwrite: how == WriteHow::Overwrite,
        }))
    }
}

/// A client of a real `sftp-server` on this machine, if there is one.
#[cfg(test)]
pub fn test_server() -> Option<Client> {
    use std::process::{Command, Stdio};
    let found = [
        "/usr/lib/ssh/sftp-server",
        "/usr/lib/openssh/sftp-server",
        "/usr/libexec/sftp-server",
        "/usr/libexec/openssh/sftp-server",
    ]
    .into_iter()
    .find(|p| std::path::Path::new(p).exists());
    let Some(program) = found else {
        println!("skipped: sftp-server not found");
        return None;
    };
    let mut server = Command::new(program)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let (r, w) = (server.stdout.take().unwrap(), server.stdin.take().unwrap());
    // It exits when the client is dropped.
    std::thread::spawn(move || server.wait());
    Some(Client::new(Box::new(r), Box::new(w)).unwrap())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::sync::{Arc, Mutex};

    // Against a real `sftp-server`.

    fn setup() -> Option<(tempfile::TempDir, FsPath, Client)> {
        let mut c = test_server()?;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap().as_bytes().to_vec();
        let root = c.realpath(&FsPath(path)).unwrap();
        Some((dir, root, c))
    }

    fn put(c: &mut Client, p: &FsPath, data: &[u8]) {
        let mut w = c.writer(p, WriteHow::CreateNew).unwrap();
        w.write_all(data).unwrap();
        w.finish().unwrap();
    }

    fn get(c: &mut Client, p: &FsPath) -> Vec<u8> {
        let mut out = Vec::new();
        c.reader(p).unwrap().read_to_end(&mut out).unwrap();
        out
    }

    fn names(c: &mut Client, p: &FsPath) -> Vec<Vec<u8>> {
        let mut names: Vec<_> = c.list(p).unwrap().into_iter().map(|e| e.name).collect();
        names.sort();
        names
    }

    /// Bytes without a short period, so that a misplaced block shows.
    fn noise(len: usize) -> Vec<u8> {
        let mut x = 1u32;
        std::iter::repeat_with(|| {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (x >> 24) as u8
        })
        .take(len)
        .collect()
    }

    fn symlink(to: &FsPath, at: &FsPath) {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        std::os::unix::fs::symlink(OsStr::from_bytes(&to.0), OsStr::from_bytes(&at.0)).unwrap();
    }

    #[test]
    fn roundtrip_sizes() {
        let Some((_d, root, mut c)) = setup() else {
            return;
        };
        for size in [0, 1, 32768, 32769, 5 << 20] {
            let p = root.join(size.to_string().as_bytes());
            let data = noise(size);
            put(&mut c, &p, &data);
            assert_eq!(c.stat(&p).unwrap().size, size as u64);
            assert!(get(&mut c, &p) == data, "{size} bytes differ");
        }
    }

    #[test]
    fn list_and_links() {
        let Some((_d, root, mut c)) = setup() else {
            return;
        };
        c.mkdir(&root.join(b"dir"), None).unwrap();
        put(&mut c, &root.join(b"file"), b"abc");
        symlink(&root.join(b"dir"), &root.join(b"to_dir"));
        symlink(&root.join(b"file"), &root.join(b"to_file"));
        symlink(&root.join(b"nowhere"), &root.join(b"broken"));

        let list = c.list(&root).unwrap();
        let of = |n: &[u8]| {
            let e = list.iter().find(|e| e.name == n).unwrap();
            (e.meta.kind, e.target)
        };
        assert_eq!(list.len(), 5);
        assert_eq!(of(b"dir"), (Kind::Dir, None));
        assert_eq!(of(b"file"), (Kind::File, None));
        assert_eq!(of(b"to_dir"), (Kind::Symlink, Some(Kind::Dir)));
        assert_eq!(of(b"to_file"), (Kind::Symlink, Some(Kind::File)));
        assert_eq!(of(b"broken"), (Kind::Symlink, None));

        let link = root.join(b"to_file");
        assert_eq!(c.lstat(&link).unwrap().kind, Kind::Symlink);
        assert_eq!(c.stat(&link).unwrap().size, 3);
        assert_eq!(c.realpath(&link).unwrap(), root.join(b"file"));
        let moved = root.join(b"moved");
        c.rename_new(&link, &moved).unwrap();
        assert_eq!(c.lstat(&moved).unwrap().kind, Kind::Symlink);
        c.remove(&root.join(b"to_dir")).unwrap();
        assert_eq!(c.stat(&root.join(b"dir")).unwrap().kind, Kind::Dir);
    }

    #[test]
    fn rename_new_never_overwrites() {
        let Some((_d, root, mut c)) = setup() else {
            return;
        };
        let (a, b, d) = (root.join(b"a"), root.join(b"b"), root.join(b"d"));
        let broken = root.join(b"broken");
        put(&mut c, &a, b"one");
        put(&mut c, &b, b"two");
        c.mkdir(&d, None).unwrap();
        symlink(&root.join(b"nowhere"), &broken);
        for to in [&b, &d, &broken] {
            assert_eq!(c.rename_new(&a, to), Err(FsError::Exists));
        }
        assert_eq!(get(&mut c, &a), b"one");
        assert_eq!(get(&mut c, &b), b"two");
        c.rename_new(&a, &root.join(b"new")).unwrap();
        assert_eq!(c.stat(&a), Err(FsError::NotFound));
        assert_eq!(get(&mut c, &root.join(b"new")), b"one");
    }

    #[test]
    fn replace_overwrites() {
        let Some((_d, root, mut c)) = setup() else {
            return;
        };
        let (a, b) = (root.join(b"a"), root.join(b"b"));
        put(&mut c, &a, b"new");
        put(&mut c, &b, b"old");
        assert_eq!(c.replace(&a, &b), Ok(true));
        assert_eq!(get(&mut c, &b), b"new");
        assert_eq!(names(&mut c, &root), [b"b".to_vec()]);
    }

    #[test]
    fn attrs_roundtrip() {
        let Some((_d, root, mut c)) = setup() else {
            return;
        };
        let a = root.join(b"a");
        put(&mut c, &a, b"x");
        c.set_attrs(&a, Some(0o640), Some(1_600_000_000)).unwrap();
        let meta = c.stat(&a).unwrap();
        assert_eq!(meta.mtime, Some(1_600_000_000));
        assert_eq!(meta.mode, Some(0o640));
        assert_eq!(meta.kind, Kind::File);
        c.set_attrs(&a, Some(0o400), None).unwrap();
        c.set_attrs(&a, None, Some(5)).unwrap();
        let meta = c.stat(&a).unwrap();
        assert_eq!((meta.mode, meta.mtime), (Some(0o400), Some(5)));
        // The protocol has 32 unsigned bits for a time.
        assert!(matches!(
            c.set_attrs(&a, None, Some(-5)),
            Err(FsError::Other(_))
        ));
        assert_eq!(c.stat(&a).unwrap().mtime, Some(5));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn non_utf8_names() {
        let Some((_d, root, mut c)) = setup() else {
            return;
        };
        let a = root.join(b"\xff");
        put(&mut c, &a, b"raw");
        assert_eq!(names(&mut c, &root), [b"\xff".to_vec()]);
        assert_eq!(get(&mut c, &a), b"raw");
    }

    #[test]
    fn missing_is_not_found() {
        let Some((_d, root, mut c)) = setup() else {
            return;
        };
        let p = root.join(b"nothing");
        assert_eq!(c.stat(&p), Err(FsError::NotFound));
        assert_eq!(c.lstat(&p), Err(FsError::NotFound));
        assert_eq!(c.remove(&p), Err(FsError::NotFound));
        assert!(matches!(c.list(&p), Err(FsError::NotFound)));
        assert!(matches!(c.reader(&p), Err(FsError::NotFound)));
        assert_eq!(c.rename_new(&p, &root.join(b"x")), Err(FsError::NotFound));
    }

    #[test]
    fn mkdir_and_rmdir() {
        let Some((_d, root, mut c)) = setup() else {
            return;
        };
        let d = root.join(b"d");
        c.mkdir(&d, Some(0o700)).unwrap();
        assert_eq!(c.stat(&d).unwrap().mode, Some(0o700));
        assert_eq!(c.mkdir(&d, None), Err(FsError::Exists));
        // The same status without anything in the way is not `Exists`.
        put(&mut c, &d.join(b"x"), b"x");
        assert!(matches!(c.rmdir(&d), Err(FsError::Other(_))));
        c.remove(&d.join(b"x")).unwrap();
        c.rmdir(&d).unwrap();
        assert_eq!(names(&mut c, &root), Vec::<Vec<u8>>::new());
    }

    #[test]
    fn create_new_is_private_and_exclusive() {
        let Some((_d, root, mut c)) = setup() else {
            return;
        };
        let (a, broken) = (root.join(b"a"), root.join(b"broken"));
        put(&mut c, &a, b"keep");
        assert_eq!(c.stat(&a).unwrap().mode, Some(0o600));
        symlink(&root.join(b"nowhere"), &broken);
        for p in [&a, &broken] {
            assert!(matches!(
                c.writer(p, WriteHow::CreateNew),
                Err(FsError::Exists)
            ));
        }
        assert_eq!(get(&mut c, &a), b"keep");
        assert_eq!(c.stat(&root.join(b"nowhere")), Err(FsError::NotFound));
    }

    #[test]
    fn overwrite_keeps_the_mode_and_cuts_the_tail_at_the_end() {
        let Some((_d, root, mut c)) = setup() else {
            return;
        };
        let a = root.join(b"a");
        put(&mut c, &a, b"a longer text");
        c.set_attrs(&a, Some(0o751), None).unwrap();
        let mut w = c.writer(&a, WriteHow::Overwrite).unwrap();
        w.write_all(b"short").unwrap();
        w.flush().unwrap();
        drop(w);
        assert_eq!(get(&mut c, &a), b"shortger text");

        let mut w = c.writer(&a, WriteHow::Overwrite).unwrap();
        w.write_all(b"short").unwrap();
        w.finish().unwrap();
        assert_eq!(get(&mut c, &a), b"short");
        assert_eq!(c.stat(&a).unwrap().mode, Some(0o751));
        let missing = c.writer(&root.join(b"b"), WriteHow::Overwrite);
        assert!(matches!(missing, Err(FsError::NotFound)));
    }

    #[test]
    fn length_is_set_only_after_every_write_succeeded() {
        // Status of WRITE (6) and FSETSTAT (10); how many FSETSTAT there are.
        for (write, resize, sent) in [(0, 0, 1), (4, 0, 0), (0, 4, 1)] {
            let (fake, mut c) = Fake::connect(&[], move |kind, id, _| {
                vec![match kind {
                    3 => handle(id),
                    6 => status(id, write),
                    10 => status(id, resize),
                    _ => status(id, 0),
                }]
            });
            let mut w = c.writer(&p("f"), WriteHow::Overwrite).unwrap();
            w.write_all(b"x").unwrap();
            assert_eq!(w.finish().is_ok(), write + resize == 0);
            assert_eq!(fake.seen(10).len(), sent);
            assert_eq!(fake.seen(4).len(), 1);
            assert_eq!(c.remove(&p("f")), Ok(()));
        }
    }

    #[test]
    fn usable_after_an_abandoned_transfer() {
        let Some((_d, root, mut c)) = setup() else {
            return;
        };
        let (a, b) = (root.join(b"a"), root.join(b"b"));
        let data = noise(5 << 20);
        put(&mut c, &a, &data);

        let mut r = c.reader(&a).unwrap();
        r.read_exact(&mut vec![0; 1 << 20]).unwrap();
        drop(r);
        assert_eq!(c.stat(&a).unwrap().size, data.len() as u64);

        let mut w = c.writer(&b, WriteHow::CreateNew).unwrap();
        w.write_all(&data[..1 << 20]).unwrap();
        drop(w);
        c.remove(&b).unwrap();
        assert!(get(&mut c, &a) == data);
    }

    // Against a scripted one.

    fn int(v: u32) -> Vec<u8> {
        v.to_be_bytes().to_vec()
    }

    fn long(v: u64) -> Vec<u8> {
        v.to_be_bytes().to_vec()
    }

    fn string(s: &[u8]) -> Vec<u8> {
        [int(s.len() as u32), s.to_vec()].concat()
    }

    fn packet(kind: u8, body: &[u8]) -> Vec<u8> {
        [&int(body.len() as u32 + 1)[..], &[kind], body].concat()
    }

    fn version(extensions: &[&[u8]]) -> Vec<u8> {
        let mut body = int(3);
        for name in extensions {
            body.extend([string(name), string(b"1")].concat());
        }
        packet(2, &body)
    }

    fn status(id: u32, code: u32) -> Vec<u8> {
        let body = [int(id), int(code), string(b"message"), string(b"")];
        packet(101, &body.concat())
    }

    fn handle(id: u32) -> Vec<u8> {
        packet(102, &[int(id), string(b"h")].concat())
    }

    fn data(id: u32, data: &[u8]) -> Vec<u8> {
        packet(103, &[int(id), string(data)].concat())
    }

    fn listing(id: u32, names: &[(&[u8], u32)]) -> Vec<u8> {
        let mut body = [int(id), int(names.len() as u32)].concat();
        for (name, mode) in names {
            body.extend([string(name), string(b""), int(4), int(*mode)].concat());
        }
        packet(104, &body)
    }

    /// A server whose folder never ends, unless it does after `parts` replies of two
    /// names.
    fn endless(name: &'static [u8], parts: usize) -> (Fake, Client) {
        let mut left = parts;
        Fake::connect(&[], move |kind, id, _| {
            vec![match kind {
                11 => handle(id),
                12 if left == 0 => status(id, 1),
                12 => {
                    left -= 1;
                    listing(id, &[(name, 0o100_644), (b"b", 0o100_644)])
                }
                _ => status(id, 0),
            }]
        })
    }

    #[test]
    fn endless_folder_is_given_up() {
        // Names that are left out count too.
        for name in [&b"a"[..], b"../a"] {
            let (fake, mut c) = endless(name, usize::MAX);
            c.max_entries = 10;
            let Err(FsError::Other(why)) = c.list(&p("d")) else {
                panic!("it was listed");
            };
            assert!(why.contains("more than 10 entries"), "{why}");
            assert_eq!(fake.seen(12).len(), 6);
            // The folder is closed and the connection still good.
            assert_eq!(fake.seen(4).len(), 1);
            assert_eq!(c.remove(&p("f")), Ok(()));
        }
        let (_, mut c) = endless(b"a", 5);
        assert_eq!(c.max_entries, 1_000_000);
        c.max_entries = 10;
        assert_eq!(c.list(&p("d")).unwrap().len(), 10);
    }

    /// Type, id and body of a request in; reply packets out.
    type Handler = Box<dyn FnMut(u8, u32, &[u8]) -> Vec<Vec<u8>> + Send>;

    /// The server end of both streams. It answers a request as soon as it is
    /// written; reading with nothing to read is the end of the stream, so a client
    /// that waits for a reply it has not asked for fails instead of hanging.
    struct State {
        requests: Vec<u8>,
        replies: std::collections::VecDeque<Vec<u8>>,
        handler: Handler,
        seen: Vec<(u8, Vec<u8>)>,
        in_flight: usize,
        most_in_flight: usize,
    }

    #[derive(Clone)]
    struct Fake(Arc<Mutex<State>>);

    impl Fake {
        fn connect(
            extensions: &[&[u8]],
            mut handler: impl FnMut(u8, u32, &[u8]) -> Vec<Vec<u8>> + Send + 'static,
        ) -> (Fake, Client) {
            let hello = version(extensions);
            let fake = Fake(Arc::new(Mutex::new(State {
                requests: Vec::new(),
                replies: Default::default(),
                handler: Box::new(move |kind, id, body| match kind {
                    1 => vec![hello.clone()],
                    _ => handler(kind, id, body),
                }),
                seen: Vec::new(),
                in_flight: 0,
                most_in_flight: 0,
            })));
            let client = Client::new(Box::new(fake.clone()), Box::new(fake.clone())).unwrap();
            (fake, client)
        }

        /// Bodies of the requests of one type.
        fn seen(&self, kind: u8) -> Vec<Vec<u8>> {
            let state = self.0.lock().unwrap();
            let of_kind = state.seen.iter().filter(|(k, _)| *k == kind);
            of_kind.map(|(_, body)| body.clone()).collect()
        }

        fn most_in_flight(&self) -> usize {
            self.0.lock().unwrap().most_in_flight
        }
    }

    impl Write for Fake {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let state = &mut *self.0.lock().unwrap();
            state.requests.extend_from_slice(buf);
            while let Some(len) = state.requests.first_chunk() {
                let end = 4 + u32::from_be_bytes(*len) as usize;
                if state.requests.len() < end {
                    break;
                }
                let request: Vec<u8> = state.requests.drain(..end).collect();
                let id = u32::from_be_bytes(request[5..9].try_into().unwrap());
                state.seen.push((request[4], request[9..].to_vec()));
                state.in_flight += 1;
                state.most_in_flight = state.most_in_flight.max(state.in_flight);
                let replies = (state.handler)(request[4], id, &request[9..]);
                state.replies.extend(replies);
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Read for Fake {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let state = &mut *self.0.lock().unwrap();
            let Some(packet) = state.replies.front_mut() else {
                return Ok(0);
            };
            let n = buf.len().min(packet.len());
            buf[..n].copy_from_slice(&packet[..n]);
            packet.drain(..n);
            if packet.is_empty() {
                state.replies.pop_front();
                state.in_flight = state.in_flight.saturating_sub(1);
            }
            Ok(n)
        }
    }

    /// Offset and length of a READ of the handle `h`.
    fn read_args(body: &[u8]) -> (usize, usize) {
        let offset = u64::from_be_bytes(body[5..13].try_into().unwrap());
        let len = u32::from_be_bytes(body[13..17].try_into().unwrap());
        (offset as usize, len as usize)
    }

    /// A server with one file that never sends more than `most` bytes at once.
    fn file_server(
        content: Vec<u8>,
        most: usize,
    ) -> impl FnMut(u8, u32, &[u8]) -> Vec<Vec<u8>> + Send + 'static {
        move |kind, id, body| {
            vec![match kind {
                3 => handle(id),
                5 => {
                    let (offset, len) = read_args(body);
                    match content.get(offset..).filter(|rest| !rest.is_empty()) {
                        Some(rest) => data(id, &rest[..rest.len().min(len).min(most)]),
                        None => status(id, 1),
                    }
                }
                _ => status(id, 0),
            }]
        }
    }

    fn p(s: &str) -> FsPath {
        FsPath(s.as_bytes().to_vec())
    }

    #[test]
    fn short_reads_are_refetched() {
        let content = noise(70_000);
        let (fake, mut c) = Fake::connect(&[], file_server(content.clone(), 10));
        assert!(get(&mut c, &p("f")) == content);
        assert_eq!(read_args(&fake.seen(5)[0]), (0, 32768));
        assert_eq!(fake.seen(4).len(), 1);
    }

    #[test]
    fn out_of_order_replies() {
        let content = noise(65_000);
        let mut server = file_server(content.clone(), usize::MAX);
        let mut held = Vec::new();
        let (_, mut c) = Fake::connect(&[], move |kind, id, body| {
            let reply = server(kind, id, body);
            if kind == 5 && read_args(body).0 == 0 {
                held = reply;
                return Vec::new();
            }
            [reply, std::mem::take(&mut held)].concat()
        });
        assert!(get(&mut c, &p("f")) == content);
    }

    #[test]
    fn data_after_the_end_is_not_joined_on() {
        // The file grew between two reads: there is a hole before the second block.
        let (_, mut c) = Fake::connect(&[], |kind, id, body| {
            vec![match kind {
                3 => handle(id),
                5 if read_args(body).0 == 32768 => data(id, b"late"),
                5 if read_args(body).0 == 0 => data(id, b"start"),
                5 => status(id, 1),
                _ => status(id, 0),
            }]
        });
        assert_eq!(get(&mut c, &p("f")), b"start");
        assert_eq!(c.remove(&p("f")), Ok(()));
    }

    #[test]
    fn read_error_comes_after_the_data_before_it() {
        let (fake, mut c) = Fake::connect(&[], |kind, id, body| {
            vec![match kind {
                3 => handle(id),
                5 if read_args(body).0 == 0 => data(id, &[7; 32768]),
                5 => status(id, 4),
                _ => status(id, 0),
            }]
        });
        let mut r = c.reader(&p("f")).unwrap();
        let mut out = Vec::new();
        let e = r.read_to_end(&mut out).unwrap_err();
        assert_eq!(FsError::from(e), FsError::Other("message".into()));
        assert_eq!(out, [7; 32768]);
        drop(r);
        assert_eq!(fake.seen(4).len(), 1);
        assert_eq!(c.remove(&p("f")), Ok(()));
    }

    #[test]
    fn protocol_error_is_not_followed_by_the_end() {
        // The first block comes short, the second is past the end, and the reply
        // for the rest of the first is too long.
        let (_, mut c) = Fake::connect(&[], |kind, id, body| {
            vec![match kind {
                3 => handle(id),
                5 if read_args(body).0 == 0 => data(id, b"start"),
                5 if read_args(body).0 == 5 => data(id, &vec![0; read_args(body).1 + 1]),
                5 => status(id, 1),
                _ => status(id, 0),
            }]
        });
        let mut r = c.reader(&p("f")).unwrap();
        for _ in 0..4 {
            let e = r.read(&mut [0; 10]).unwrap_err();
            assert!(matches!(FsError::from(e), FsError::Disconnected(_)));
        }
    }

    #[test]
    fn close_error_is_reported_and_survived() {
        let (fake, mut c) = Fake::connect(&[], |kind, id, _| {
            vec![match kind {
                3 => handle(id),
                4 => status(id, 4),
                _ => status(id, 0),
            }]
        });
        let mut w = c.writer(&p("f"), WriteHow::CreateNew).unwrap();
        w.write_all(b"x").unwrap();
        assert_eq!(w.finish(), Err(FsError::Other("message".into())));
        assert_eq!(fake.seen(4).len(), 1);
        assert_eq!(c.remove(&p("f")), Ok(()));
    }

    #[test]
    fn one_late_write_error_is_reported() {
        let mut writes = 0;
        let (fake, mut c) = Fake::connect(&[], move |kind, id, _| {
            writes += u32::from(kind == 6);
            vec![match kind {
                3 => handle(id),
                6 if writes == 7 => status(id, 4),
                _ => status(id, 0),
            }]
        });
        // Ten blocks: all are sent before the first reply is read.
        let mut w = c.writer(&p("f"), WriteHow::CreateNew).unwrap();
        w.write_all(&vec![0; 10 * 32768]).unwrap();
        assert_eq!(w.finish(), Err(FsError::Other("message".into())));
        assert_eq!(fake.seen(6).len(), 10);
        assert_eq!(c.remove(&p("f")), Ok(()));
    }

    #[test]
    fn realpath_must_be_absolute() {
        for (path, good) in [
            (&b"/home/me"[..], true),
            (b"/C:/Users", true),
            (b"", false),
            (b"home", false),
            (b"/a\0b", false),
        ] {
            let (_, mut c) = Fake::connect(&[], move |_, id, _| vec![listing(id, &[(path, 0)])]);
            match c.realpath(&p(".")) {
                Ok(p) => assert!(good && p.0 == path),
                Err(e) => assert!(!good && matches!(e, FsError::Other(_))),
            }
        }
    }

    #[test]
    fn write_error_is_reported_and_survived() {
        let (fake, mut c) = Fake::connect(&[], |kind, id, _| {
            vec![match kind {
                3 => handle(id),
                6 => status(id, 4),
                _ => status(id, 0),
            }]
        });
        let failed = FsError::Other("message".into());
        // Small: noticed by `finish`.
        let mut w = c.writer(&p("f"), WriteHow::CreateNew).unwrap();
        w.write_all(b"x").unwrap();
        assert_eq!(w.finish(), Err(failed.clone()));
        // Large: stops the writing.
        let mut w = c.writer(&p("f"), WriteHow::CreateNew).unwrap();
        let e = w.write_all(&vec![0; 8 << 20]).unwrap_err();
        assert_eq!(FsError::from(e), failed);
        drop(w);
        assert_eq!(fake.seen(4).len(), 2);
        assert!(fake.seen(6).len() < 80);
        assert_eq!(c.remove(&p("f")), Ok(()));
    }

    #[test]
    fn in_flight_is_bounded() {
        let content = noise(8 << 20);
        let (fake, mut c) = Fake::connect(&[], file_server(content.clone(), usize::MAX));
        assert!(get(&mut c, &p("f")) == content);
        assert_eq!(fake.most_in_flight(), 64);

        let (fake, mut c) = Fake::connect(&[], file_server(Vec::new(), 0));
        put(&mut c, &p("f"), &content);
        assert_eq!(fake.most_in_flight(), 64);

        let mut listed = false;
        let (fake, mut c) = Fake::connect(&[], move |kind, id, _| {
            vec![match kind {
                11 => handle(id),
                12 if !listed => {
                    listed = true;
                    let names: Vec<_> = (0..200).map(|i| format!("{i}")).collect();
                    let links: Vec<_> = names.iter().map(|n| (n.as_bytes(), 0o120_777)).collect();
                    listing(id, &links)
                }
                12 => status(id, 1),
                17 => packet(105, &[int(id), int(4), int(0o040_755)].concat()),
                _ => status(id, 0),
            }]
        });
        let list = c.list(&p("d")).unwrap();
        assert_eq!(list.len(), 200);
        assert!(list.iter().all(|e| e.target == Some(Kind::Dir)));
        assert_eq!(fake.most_in_flight(), 64);
    }

    #[test]
    fn hostile_names_dropped() {
        let mut listed = false;
        let (_, mut c) = Fake::connect(&[], move |kind, id, _| {
            let names: [(&[u8], u32); 6] = [
                (b"../x", 0o100_644),
                (b"a/b", 0o100_644),
                (b".", 0o040_755),
                (b"..", 0o040_755),
                (b"", 0o100_644),
                (b"ok", 0o104_755),
            ];
            vec![match kind {
                11 => handle(id),
                12 if !std::mem::replace(&mut listed, true) => listing(id, &names),
                12 => status(id, 1),
                _ => status(id, 0),
            }]
        });
        let list = c.list(&p("d")).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, b"ok");
        assert_eq!(list[0].meta.kind, Kind::File);
        assert_eq!(list[0].meta.mode, Some(0o4755));
    }

    fn connect_to(bytes: &[u8]) -> Result<Client, FsError> {
        Client::new(Box::new(Cursor::new(bytes.to_vec())), Box::new(io::sink()))
    }

    #[test]
    fn shell_banner() {
        let banner = |bytes: &[u8]| match connect_to(bytes) {
            Err(FsError::Other(msg)) => msg,
            other => panic!("{:?}", other.err()),
        };
        assert!(banner(b"Welcome to host\n").contains("Welcome to host"));
        assert!(banner(b"\n\n  Welcome\nmore\n").ends_with("Welcome"));
        // Without a newline the text runs into the first packet.
        let glued = [b"hello".to_vec(), version(&[])].concat();
        assert!(banner(&glued).ends_with("hello"));
        assert!(banner(&[b'x'; 5000]).len() < 300);
    }

    #[test]
    fn eof_is_disconnected() {
        assert!(matches!(connect_to(b""), Err(FsError::Disconnected(_))));

        // Requests are numbered from 1.
        let mut cut = data(2, &[7; 32768]);
        cut.truncate(1000);
        let mut c = connect_to(&[version(&[]), handle(1), cut].concat()).unwrap();
        let mut r = c.reader(&p("f")).unwrap();
        let e = r.read_to_end(&mut Vec::new()).unwrap_err();
        assert!(matches!(FsError::from(e), FsError::Disconnected(_)));
        drop(r);
        assert!(matches!(c.stat(&p("f")), Err(FsError::Disconnected(_))));
    }

    #[test]
    fn protocol_errors_end_the_session() {
        // Each is followed by what would be a good reply to the next request.
        let bad: [(&str, Vec<u8>); 5] = [
            ("unknown id", data(77, b"x")),
            ("too much data", data(2, &[0; 32769])),
            ("no data", data(2, b"")),
            ("wrong type", handle(2)),
            ("not a packet", b"garbage".to_vec()),
        ];
        for (what, reply) in bad {
            let ok = (3..20).flat_map(|id| status(id, 0)).collect();
            let mut c = connect_to(&[version(&[]), handle(1), reply, ok].concat()).unwrap();
            let mut r = c.reader(&p("f")).unwrap();
            let e = r.read(&mut [0; 10]).unwrap_err();
            assert!(
                matches!(FsError::from(e), FsError::Disconnected(_)),
                "{what}"
            );
            drop(r);
            assert!(
                matches!(c.remove(&p("f")), Err(FsError::Disconnected(_))),
                "{what}"
            );
        }
    }

    #[test]
    fn statuses_become_errors() {
        for (code, expected) in [
            (2, FsError::NotFound),
            (3, FsError::Denied),
            (4, FsError::Other("message".into())),
            (6, FsError::Disconnected("message".into())),
            (7, FsError::Disconnected("message".into())),
            (8, FsError::Other("message".into())),
        ] {
            let (_, mut c) = Fake::connect(&[], move |_, id, _| vec![status(id, code)]);
            assert_eq!(c.remove(&p("f")), Err(expected));
        }
    }

    #[test]
    fn replace_needs_the_extension() {
        let ok = |_: u8, id: u32, _: &[u8]| vec![status(id, 0)];
        let (fake, mut c) = Fake::connect(&[], ok);
        assert_eq!(c.replace(&p("a"), &p("b")), Ok(false));
        assert_eq!(fake.0.lock().unwrap().seen.len(), 1, "only the handshake");
        let (_, mut c) = Fake::connect(&[b"posix-rename@openssh.com"], ok);
        assert_eq!(c.replace(&p("a"), &p("b")), Ok(true));
    }

    #[test]
    fn rename_new_checks_the_target_itself() {
        // RENAME (18) would succeed here, as on servers that overwrite.
        let (fake, mut c) = Fake::connect(&[], |kind, id, _| {
            vec![match kind {
                7 => packet(105, &[int(id), int(0)].concat()),
                _ => status(id, 0),
            }]
        });
        assert_eq!(c.rename_new(&p("a"), &p("b")), Err(FsError::Exists));
        assert!(fake.seen(18).is_empty());
        // No permissions, no kind.
        assert_eq!(c.lstat(&p("b")).unwrap().kind, Kind::Other);
    }

    #[test]
    fn limits_only_lower_the_block_size() {
        // Packet, read, write, handles; zero means "not stated".
        for (read, write, asked, sent) in [
            (1000, 500, 1000, 500),
            (0, 0, 32768, 32768),
            (261_120, 261_120, 32768, 32768),
        ] {
            let mut server = file_server(noise(10), usize::MAX);
            let (fake, mut c) = Fake::connect(&[b"limits@openssh.com"], move |kind, id, body| {
                if kind == 200 {
                    let limits = [long(262_144), long(read), long(write), long(0)];
                    return vec![packet(201, &[int(id), limits.concat()].concat())];
                }
                server(kind, id, body)
            });
            get(&mut c, &p("f"));
            assert_eq!(read_args(&fake.seen(5)[0]).1, asked);
            put(&mut c, &p("f"), &[0; 40_000]);
            let len = u32::from_be_bytes(fake.seen(6)[0][13..17].try_into().unwrap());
            assert_eq!(len, sent);
        }
    }
}
