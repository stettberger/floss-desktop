//! OBEX (IrOBEX 1.5) over a byte stream, as used by the Bluetooth Object
//! Push Profile: packet codec, a push server and a push client.
//!
//! Over L2CAP (GOEP 2.0) both sides may use Single Response Mode (SRM): the
//! client asks with an SRM header in its first PUT, the server confirms it
//! in its first response and from then on answers only the final PUT (or
//! an error). A server may hold the client back with SRMP "wait" in a
//! response; the client then waits for the next response, too.
//!
//! Not supported: GET, SETPATH, authentication.

use std::fmt;
use std::future::Future;
use std::io;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Object Push Profile service class (16-bit UUID).
pub const OPP_UUID16: u16 = 0x1105;

/// Largest packet we accept, and the maximum we advertise. The transport is
/// a stream in both cases (Floss hands out RFCOMM and L2CAP as stream
/// sockets and cuts SDUs itself), so this is not bound to an MTU.
pub const MAX_PACKET: u16 = 0xFFFF;

const OBEX_VERSION: u8 = 0x10;

pub mod op {
    pub const CONNECT: u8 = 0x80;
    pub const DISCONNECT: u8 = 0x81;
    pub const PUT: u8 = 0x02;
    pub const PUT_FINAL: u8 = 0x82;
    pub const GET: u8 = 0x03;
    pub const GET_FINAL: u8 = 0x83;
    pub const SETPATH: u8 = 0x85;
    pub const ABORT: u8 = 0xFF;
}

pub mod rsp {
    pub const CONTINUE: u8 = 0x90;
    pub const NOT_FOUND: u8 = 0xC4;
    pub const SUCCESS: u8 = 0xA0;
    pub const BAD_REQUEST: u8 = 0xC0;
    pub const FORBIDDEN: u8 = 0xC3;
    pub const NOT_ACCEPTABLE: u8 = 0xC6;
    pub const LENGTH_REQUIRED: u8 = 0xCB;
    pub const ENTITY_TOO_LARGE: u8 = 0xCD;
    pub const INTERNAL_SERVER_ERROR: u8 = 0xD0;
    pub const NOT_IMPLEMENTED: u8 = 0xD1;
    pub const SERVICE_UNAVAILABLE: u8 = 0xD3;
}

/// Application parameters (PBAP, MAP): tag, length, value triplets.
pub const APP_PARAMS: u8 = 0x4C;

pub fn app_params(tags: &[(u8, Vec<u8>)]) -> Header {
    let mut d = Vec::new();
    for (t, v) in tags {
        d.push(*t);
        d.push(v.len() as u8);
        d.extend(v);
    }
    Header::Other(APP_PARAMS, d)
}

/// All application parameters among `headers`, by tag.
pub fn parse_app_params(headers: &[Header]) -> std::collections::HashMap<u8, Vec<u8>> {
    let mut out = std::collections::HashMap::new();
    for h in headers {
        if let Header::Other(APP_PARAMS, d) = h {
            let mut i = 0;
            while i + 2 <= d.len() {
                let (t, l) = (d[i], d[i + 1] as usize);
                if i + 2 + l > d.len() {
                    break;
                }
                out.insert(t, d[i + 2..i + 2 + l].to_vec());
                i += 2 + l;
            }
        }
    }
    out
}

/// A 128-bit UUID in its 16 bytes, from its text form.
pub fn uuid_bytes(s: &str) -> Vec<u8> {
    let hex: String = s.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    (0..hex.len() / 2).filter_map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok()).collect()
}

pub mod hid {
    pub const NAME: u8 = 0x01;
    pub const DESCRIPTION: u8 = 0x05;
    pub const TYPE: u8 = 0x42;
    pub const LENGTH: u8 = 0xC3;
    pub const TARGET: u8 = 0x46;
    pub const BODY: u8 = 0x48;
    pub const END_OF_BODY: u8 = 0x49;
    pub const WHO: u8 = 0x4A;
    pub const CONNECTION_ID: u8 = 0xCB;
    pub const SRM: u8 = 0x97;
    pub const SRMP: u8 = 0x98;
}

/// SRM header value "enable"; SRMP value "wait".
const SRM_ENABLE: u8 = 0x01;
const SRMP_WAIT: u8 = 0x01;

fn srm_header() -> Header {
    Header::Other(hid::SRM, vec![SRM_ENABLE])
}

fn has_one_byte(headers: &[Header], id: u8, value: u8) -> bool {
    headers.iter().any(|h| matches!(h, Header::Other(i, d) if *i == id && d.first() == Some(&value)))
}

#[derive(Debug, Clone, PartialEq)]
pub enum Header {
    Name(String),
    Description(String),
    Type(String),
    Length(u32),
    Target(Vec<u8>),
    Who(Vec<u8>),
    ConnectionId(u32),
    Body(Vec<u8>),
    EndOfBody(Vec<u8>),
    /// Unknown header: id and raw value (without the length prefix).
    Other(u8, Vec<u8>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Packet {
    /// Opcode (request) or response code.
    pub code: u8,
    /// CONNECT request/response only: (version, flags, max packet length).
    pub connect: Option<(u8, u8, u16)>,
    pub headers: Vec<Header>,
}

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

fn put_text(out: &mut Vec<u8>, id: u8, s: &str) {
    if s.is_empty() {
        out.extend([id, 0, 3]);
        return;
    }
    let units: Vec<u16> = s.encode_utf16().collect();
    let len = 3 + units.len() * 2 + 2;
    out.extend([id]);
    out.extend((len as u16).to_be_bytes());
    for u in units {
        out.extend(u.to_be_bytes());
    }
    out.extend([0, 0]);
}

fn put_bytes(out: &mut Vec<u8>, id: u8, data: &[u8]) {
    out.push(id);
    out.extend(((data.len() + 3) as u16).to_be_bytes());
    out.extend(data);
}

impl Header {
    fn encode(&self, out: &mut Vec<u8>) {
        match self {
            Header::Name(s) => put_text(out, hid::NAME, s),
            Header::Description(s) => put_text(out, hid::DESCRIPTION, s),
            Header::Type(s) => {
                let mut b = s.as_bytes().to_vec();
                b.push(0);
                put_bytes(out, hid::TYPE, &b);
            }
            Header::Length(v) => {
                out.push(hid::LENGTH);
                out.extend(v.to_be_bytes());
            }
            Header::ConnectionId(v) => {
                out.push(hid::CONNECTION_ID);
                out.extend(v.to_be_bytes());
            }
            Header::Target(d) => put_bytes(out, hid::TARGET, d),
            Header::Who(d) => put_bytes(out, hid::WHO, d),
            Header::Body(d) => put_bytes(out, hid::BODY, d),
            Header::EndOfBody(d) => put_bytes(out, hid::END_OF_BODY, d),
            Header::Other(id, d) => match id >> 6 {
                0 | 1 => put_bytes(out, *id, d),
                2 => out.extend([*id, d.first().copied().unwrap_or(0)]),
                _ => {
                    let mut v = [0u8; 4];
                    for (i, b) in d.iter().take(4).enumerate() {
                        v[i] = *b;
                    }
                    out.push(*id);
                    out.extend(v);
                }
            },
        }
    }
}

fn decode_text(d: &[u8]) -> String {
    let units: Vec<u16> = d
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_be_bytes(*c))
        .collect();
    String::from_utf16_lossy(&units)
        .trim_end_matches('\0')
        .to_string()
}

fn parse_headers(buf: &[u8]) -> io::Result<Vec<Header>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < buf.len() {
        let id = buf[i];
        let (data, next) = match id >> 6 {
            0 | 1 => {
                if i + 3 > buf.len() {
                    return Err(invalid("truncated header"));
                }
                let hl = u16::from_be_bytes([buf[i + 1], buf[i + 2]]) as usize;
                if hl < 3 || i + hl > buf.len() {
                    return Err(invalid("bad header length"));
                }
                (&buf[i + 3..i + hl], i + hl)
            }
            2 => {
                if i + 2 > buf.len() {
                    return Err(invalid("truncated header"));
                }
                (&buf[i + 1..i + 2], i + 2)
            }
            _ => {
                if i + 5 > buf.len() {
                    return Err(invalid("truncated header"));
                }
                (&buf[i + 1..i + 5], i + 5)
            }
        };
        let u32v = || u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
        out.push(match id {
            hid::NAME => Header::Name(decode_text(data)),
            hid::DESCRIPTION => Header::Description(decode_text(data)),
            hid::TYPE => Header::Type(
                String::from_utf8_lossy(data)
                    .trim_end_matches('\0')
                    .to_string(),
            ),
            hid::LENGTH => Header::Length(u32v()),
            hid::CONNECTION_ID => Header::ConnectionId(u32v()),
            hid::TARGET => Header::Target(data.to_vec()),
            hid::WHO => Header::Who(data.to_vec()),
            hid::BODY => Header::Body(data.to_vec()),
            hid::END_OF_BODY => Header::EndOfBody(data.to_vec()),
            _ => Header::Other(id, data.to_vec()),
        });
        i = next;
    }
    Ok(out)
}

impl Packet {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = vec![self.code, 0, 0];
        if let Some((v, f, m)) = self.connect {
            out.extend([v, f]);
            out.extend(m.to_be_bytes());
        }
        for h in &self.headers {
            h.encode(&mut out);
        }
        let len = out.len() as u16;
        out[1..3].copy_from_slice(&len.to_be_bytes());
        out
    }
}

/// Reads the rest of a packet after code and length have been read.
async fn read_rest<R: AsyncRead + Unpin>(
    r: &mut R,
    code: u8,
    len: usize,
    with_connect: bool,
) -> io::Result<Packet> {
    if len < 3 {
        return Err(invalid("packet length < 3"));
    }
    if len > MAX_PACKET as usize {
        return Err(invalid("packet too long"));
    }
    let mut body = vec![0u8; len - 3];
    r.read_exact(&mut body).await?;
    let (connect, rest) = if with_connect {
        if body.len() < 4 {
            return Err(invalid("short CONNECT packet"));
        }
        (
            Some((body[0], body[1], u16::from_be_bytes([body[2], body[3]]))),
            &body[4..],
        )
    } else {
        (None, &body[..])
    };
    Ok(Packet {
        code,
        connect,
        headers: parse_headers(rest)?,
    })
}

/// Reads one request. `Ok(None)` on clean EOF before the first byte.
pub async fn read_request<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Option<Packet>> {
    let mut first = [0u8; 1];
    if r.read(&mut first).await? == 0 {
        return Ok(None);
    }
    let mut l = [0u8; 2];
    r.read_exact(&mut l).await?;
    let code = first[0];
    read_rest(r, code, u16::from_be_bytes(l) as usize, code == op::CONNECT)
        .await
        .map(Some)
}

/// Reads one response; `expect_connect` if it answers our CONNECT.
pub async fn read_response<R: AsyncRead + Unpin>(
    r: &mut R,
    expect_connect: bool,
) -> io::Result<Packet> {
    let mut h = [0u8; 3];
    r.read_exact(&mut h).await?;
    read_rest(
        r,
        h[0],
        u16::from_be_bytes([h[1], h[2]]) as usize,
        expect_connect,
    )
    .await
}

/// The first byte of a packet if one is waiting, without blocking.
async fn try_read_byte<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Option<u8>> {
    let mut b = [0u8; 1];
    std::future::poll_fn(|cx| {
        let mut rb = tokio::io::ReadBuf::new(&mut b);
        match std::pin::Pin::new(&mut *r).poll_read(cx, &mut rb) {
            std::task::Poll::Pending => std::task::Poll::Ready(Ok(None)),
            std::task::Poll::Ready(Ok(())) if rb.filled().is_empty() => {
                std::task::Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()))
            }
            std::task::Poll::Ready(Ok(())) => std::task::Poll::Ready(Ok(Some(rb.filled()[0]))),
            std::task::Poll::Ready(Err(e)) => std::task::Poll::Ready(Err(e)),
        }
    })
    .await
}

/// Reads the rest of a response whose code byte was already read.
async fn read_response_after<R: AsyncRead + Unpin>(r: &mut R, code: u8) -> io::Result<Packet> {
    let mut l = [0u8; 2];
    r.read_exact(&mut l).await?;
    read_rest(r, code, u16::from_be_bytes(l) as usize, false).await
}

pub async fn write_packet<W: AsyncWrite + Unpin>(w: &mut W, p: &Packet) -> io::Result<()> {
    w.write_all(&p.encode()).await?;
    w.flush().await
}

// ---------------------------------------------------------------- server

#[derive(Debug, Clone, PartialEq)]
pub struct Offer {
    pub name: String,
    pub mime: Option<String>,
    pub length: Option<u64>,
}

pub trait PushHandler {
    type Out: AsyncWrite + Unpin + Send;
    /// A peer wants to push an object. `None` refuses it (respond Forbidden).
    fn offer(&mut self, offer: &Offer) -> impl Future<Output = Option<Self::Out>> + Send;
    /// Bytes of the current object written so far.
    fn progress(&mut self, written: u64);
    /// The current object ended: `true` complete and flushed, `false`
    /// aborted, refused after acceptance, or the link dropped.
    fn finished(&mut self, ok: bool) -> impl Future<Output = ()> + Send;
}

enum Obj<O> {
    Idle,
    /// Metadata seen, `offer` not yet called.
    Collecting(Offer),
    Active { out: O, written: u64 },
    /// Refused or failed: the rest of this PUT sequence is discarded.
    Refused,
}

async fn abort_obj<H: PushHandler>(h: &mut H, obj: &mut Obj<H::Out>) {
    if let Obj::Active { .. } = obj {
        *obj = Obj::Idle;
        h.finished(false).await;
    }
    *obj = Obj::Idle;
}

/// Handles one PUT packet and returns the response code.
///
/// A final PUT without Body/EndOfBody and without an object in progress is
/// an OBEX "delete"; it is acknowledged with Success and otherwise ignored
/// (`offer` is not called). Empty files arrive as EndOfBody of length 0.
async fn handle_put<H: PushHandler>(h: &mut H, obj: &mut Obj<H::Out>, req: &Packet) -> u8 {
    let fin = req.code == op::PUT_FINAL;
    let has_body = req
        .headers
        .iter()
        .any(|x| matches!(x, Header::Body(_) | Header::EndOfBody(_)));
    if let Obj::Idle = obj {
        if fin && !has_body {
            return rsp::SUCCESS;
        }
        *obj = Obj::Collecting(Offer {
            name: String::new(),
            mime: None,
            length: None,
        });
    }
    if let Obj::Collecting(offer) = obj {
        for hd in &req.headers {
            match hd {
                Header::Name(s) => offer.name = s.clone(),
                Header::Type(s) => offer.mime = Some(s.clone()),
                Header::Length(n) => offer.length = Some(*n as u64),
                _ => {}
            }
        }
        if !(has_body || fin) {
            return rsp::CONTINUE;
        }
        let offer = offer.clone();
        *obj = match h.offer(&offer).await {
            Some(out) => Obj::Active { out, written: 0 },
            None => Obj::Refused,
        };
    }
    match obj {
        Obj::Refused => {
            if fin {
                *obj = Obj::Idle;
            }
            rsp::FORBIDDEN
        }
        Obj::Active { out, written } => {
            let mut ok = true;
            for hd in &req.headers {
                if let Header::Body(d) | Header::EndOfBody(d) = hd {
                    if out.write_all(d).await.is_err() {
                        ok = false;
                        break;
                    }
                    *written += d.len() as u64;
                }
            }
            if ok {
                h.progress(*written);
                if fin {
                    ok = out.flush().await.is_ok() && out.shutdown().await.is_ok();
                }
            }
            if !ok {
                *obj = if fin { Obj::Idle } else { Obj::Refused };
                h.finished(false).await;
                return rsp::INTERNAL_SERVER_ERROR;
            }
            if fin {
                *obj = Obj::Idle;
                h.finished(true).await;
                rsp::SUCCESS
            } else {
                rsp::CONTINUE
            }
        }
        _ => rsp::INTERNAL_SERVER_ERROR,
    }
}

async fn respond<S: AsyncWrite + Unpin>(s: &mut S, code: u8) -> io::Result<()> {
    write_packet(
        s,
        &Packet {
            code,
            connect: None,
            headers: vec![],
        },
    )
    .await
}

async fn serve_inner<S: AsyncRead + AsyncWrite + Unpin, H: PushHandler>(
    stream: &mut S,
    handler: &mut H,
    obj: &mut Obj<H::Out>,
    allow_srm: bool,
) -> io::Result<()> {
    // Inside a PUT sequence (between its first and its final packet), and
    // whether that sequence runs in SRM; `silent` once an error was sent
    // under SRM, so the client gets exactly one response.
    let (mut in_put, mut srm, mut silent) = (false, false, false);
    loop {
        let req = match read_request(stream).await {
            Ok(Some(p)) => p,
            Ok(None) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e),
        };
        match req.code {
            op::CONNECT => {
                // The peer's maximum only limits our (tiny) responses.
                write_packet(
                    stream,
                    &Packet {
                        code: rsp::SUCCESS,
                        connect: Some((OBEX_VERSION, 0, MAX_PACKET)),
                        headers: vec![],
                    },
                )
                .await?;
            }
            op::DISCONNECT => {
                abort_obj(handler, obj).await;
                respond(stream, rsp::SUCCESS).await?;
                return Ok(());
            }
            op::ABORT => {
                abort_obj(handler, obj).await;
                respond(stream, rsp::SUCCESS).await?;
            }
            op::PUT | op::PUT_FINAL => {
                let first = !in_put;
                let fin = req.code == op::PUT_FINAL;
                in_put = !fin;
                if first {
                    let asked = has_one_byte(&req.headers, hid::SRM, SRM_ENABLE);
                    srm = allow_srm && asked;
                    silent = false;
                    log::debug!("PUT: peer asks for SRM: {asked}, granted: {srm}");
                }
                let code = handle_put(handler, obj, &req).await;
                let answer = if first {
                    // Confirms SRM in the first response, whatever it is.
                    true
                } else if srm {
                    !silent && (fin || code != rsp::CONTINUE)
                } else {
                    true
                };
                if answer {
                    let headers = if first && srm { vec![srm_header()] } else { vec![] };
                    write_packet(stream, &Packet { code, connect: None, headers }).await?;
                    if srm && code != rsp::CONTINUE && code != rsp::SUCCESS {
                        silent = true;
                    }
                }
                if fin {
                    srm = false;
                }
            }
            _ => respond(stream, rsp::NOT_IMPLEMENTED).await?,
        }
    }
}

/// Serves one OBEX connection until DISCONNECT or EOF. Several PUTs in
/// sequence (several files) are allowed. `allow_srm`: accept Single
/// Response Mode (only over L2CAP, GOEP 2.0).
pub async fn serve<S: AsyncRead + AsyncWrite + Unpin, H: PushHandler>(
    mut stream: S,
    handler: &mut H,
    allow_srm: bool,
) -> io::Result<()> {
    let mut obj = Obj::Idle;
    let res = serve_inner(&mut stream, handler, &mut obj, allow_srm).await;
    // Link dropped or protocol error mid-object.
    abort_obj(handler, &mut obj).await;
    res
}

// ---------------------------------------------------------------- client

#[derive(Debug)]
pub enum PushError {
    Io(io::Error),
    /// The peer answered with this response code.
    Refused(u8),
    Protocol(String),
}

impl fmt::Display for PushError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PushError::Io(e) => write!(f, "I/O error: {e}"),
            PushError::Refused(c) => write!(f, "refused by peer (OBEX response {c:#04x})"),
            PushError::Protocol(s) => write!(f, "OBEX protocol error: {s}"),
        }
    }
}

impl std::error::Error for PushError {}

/// A response code as text, for errors shown to users.
pub fn response_name(code: u8) -> String {
    match code {
        rsp::BAD_REQUEST => "bad request".into(),
        rsp::FORBIDDEN => "forbidden; allow access on the phone".into(),
        rsp::NOT_FOUND => "not found".into(),
        rsp::NOT_ACCEPTABLE => "not acceptable".into(),
        rsp::NOT_IMPLEMENTED => "not implemented".into(),
        rsp::SERVICE_UNAVAILABLE => "service unavailable".into(),
        rsp::INTERNAL_SERVER_ERROR => "internal error".into(),
        c => format!("OBEX response {c:#04x}"),
    }
}

impl From<io::Error> for PushError {
    fn from(e: io::Error) -> Self {
        PushError::Io(e)
    }
}

/// An OBEX client session; several objects may be pushed one after another.
///
/// If a future returned by `put` is dropped half-way, the session is out of
/// sync and the `Client` must not be used any more.
pub struct Client<S> {
    stream: S,
    peer_max: usize,
    /// Ask for SRM (L2CAP only).
    srm: bool,
    /// From a CONNECT with Target: sent first in every request.
    conn_id: Option<u32>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Client<S> {
    /// CONNECT; expects Success. `srm`: ask for Single Response Mode in
    /// each PUT (only over L2CAP, GOEP 2.0).
    pub async fn connect(stream: S, srm: bool) -> Result<Self, PushError> {
        Self::connect_with(stream, srm, vec![]).await
    }

    /// CONNECT to a directed service: `headers` holds its Target (and for
    /// PBAP 1.2 its application parameters); the response's ConnectionId
    /// goes into every later request.
    pub async fn connect_with(mut stream: S, srm: bool, headers: Vec<Header>) -> Result<Self, PushError> {
        write_packet(
            &mut stream,
            &Packet {
                code: op::CONNECT,
                connect: Some((OBEX_VERSION, 0, MAX_PACKET)),
                headers,
            },
        )
        .await?;
        let resp = read_response(&mut stream, true).await?;
        if resp.code != rsp::SUCCESS {
            return Err(PushError::Refused(resp.code));
        }
        let peer_max = match resp.connect {
            Some((_, _, m)) => m as usize,
            None => return Err(PushError::Protocol("CONNECT response without fields".into())),
        };
        if peer_max < 255 {
            return Err(PushError::Protocol(format!(
                "peer max packet length too small ({peer_max})"
            )));
        }
        let conn_id = resp.headers.iter().find_map(|h| match h {
            Header::ConnectionId(v) => Some(*v),
            _ => None,
        });
        Ok(Client { stream, peer_max, srm, conn_id })
    }

    /// Pushes one object. `progress` gets the bytes sent so far after each
    /// acknowledged packet. `data` is read until EOF; `length` is only
    /// announced to the peer.
    pub async fn put<R: AsyncRead + Unpin>(
        &mut self,
        name: &str,
        mime: Option<&str>,
        length: u64,
        mut data: R,
        mut progress: impl FnMut(u64),
    ) -> Result<(), PushError> {
        let mut buf = Vec::new();
        let (mut eof, mut first, mut sent) = (false, true, 0u64);
        // SRM confirmed by the server, and whether it asked us to wait for
        // its next response.
        let (mut srm, mut wait) = (false, false);
        loop {
            let mut headers = Vec::new();
            if first {
                if self.srm {
                    headers.push(srm_header());
                }
                headers.push(Header::Name(name.to_string()));
                if let Some(m) = mime {
                    headers.push(Header::Type(m.to_string()));
                }
                if let Ok(l) = u32::try_from(length) {
                    headers.push(Header::Length(l));
                }
            }
            // Packet header + other headers + the 3-byte Body/EndOfBody header.
            let overhead = Packet {
                code: op::PUT,
                connect: None,
                headers: headers.clone(),
            }
            .encode()
            .len()
                + 3;
            let cap = self
                .peer_max
                .checked_sub(overhead)
                .filter(|c| *c > 0)
                .ok_or_else(|| PushError::Protocol("headers do not fit into one packet".into()))?;
            buf.resize(cap, 0);
            let mut filled = 0;
            while !eof && filled < cap {
                match data.read(&mut buf[filled..]).await? {
                    0 => eof = true,
                    n => filled += n,
                }
            }
            // The first packet is never final: it carries the metadata.
            let fin = eof && !first;
            if fin {
                headers.push(Header::EndOfBody(buf[..filled].to_vec()));
            } else if filled > 0 {
                headers.push(Header::Body(buf[..filled].to_vec()));
            }
            write_packet(
                &mut self.stream,
                &Packet {
                    code: if fin { op::PUT_FINAL } else { op::PUT },
                    connect: None,
                    headers,
                },
            )
            .await?;
            let resp = if first || fin || !srm || wait {
                Some(read_response(&mut self.stream, false).await?)
            } else {
                // Under SRM the server answers only to refuse; look without
                // blocking.
                match try_read_byte(&mut self.stream).await? {
                    Some(code) => Some(read_response_after(&mut self.stream, code).await?),
                    None => None,
                }
            };
            if let Some(resp) = resp {
                let want = if fin { rsp::SUCCESS } else { rsp::CONTINUE };
                if resp.code != want {
                    return Err(PushError::Refused(resp.code));
                }
                if first && self.srm {
                    srm = has_one_byte(&resp.headers, hid::SRM, SRM_ENABLE);
                    log::debug!("PUT: peer grants SRM: {srm}");
                }
                wait = srm && has_one_byte(&resp.headers, hid::SRMP, SRMP_WAIT);
            }
            sent += filled as u64;
            progress(sent);
            first = false;
            if fin {
                return Ok(());
            }
        }
    }

    /// `headers` with the ConnectionId in front, if there is one.
    fn with_id(&self, mut headers: Vec<Header>) -> Vec<Header> {
        if let Some(id) = self.conn_id {
            headers.insert(0, Header::ConnectionId(id));
        }
        headers
    }

    /// GET: the whole object and the headers that came with it (Body and
    /// EndOfBody left out). Uses SRM where the client asks for it.
    pub async fn get(&mut self, headers: Vec<Header>) -> Result<(Vec<u8>, Vec<Header>), PushError> {
        let mut first_headers = self.with_id(headers);
        if self.srm {
            first_headers.insert(0, srm_header());
        }
        let (mut body, mut got) = (Vec::new(), Vec::new());
        let (mut first, mut srm, mut wait) = (true, false, false);
        loop {
            if first || !srm || wait {
                let headers = if first { std::mem::take(&mut first_headers) } else { vec![] };
                write_packet(&mut self.stream, &Packet { code: op::GET_FINAL, connect: None, headers }).await?;
            }
            let resp = read_response(&mut self.stream, false).await?;
            if first && self.srm {
                srm = has_one_byte(&resp.headers, hid::SRM, SRM_ENABLE);
            }
            wait = srm && has_one_byte(&resp.headers, hid::SRMP, SRMP_WAIT);
            for h in resp.headers {
                match h {
                    Header::Body(d) | Header::EndOfBody(d) => body.extend(d),
                    Header::Other(hid::SRM, _) | Header::Other(hid::SRMP, _) => {}
                    h => got.push(h),
                }
            }
            match resp.code {
                rsp::CONTINUE => first = false,
                rsp::SUCCESS => return Ok((body, got)),
                c => return Err(PushError::Refused(c)),
            }
        }
    }

    /// PUT of a small object held in memory (no SRM); returns the headers
    /// of the final response (MAP's PushMessage answers with a Name).
    pub async fn put_object(&mut self, headers: Vec<Header>, body: &[u8]) -> Result<Vec<Header>, PushError> {
        let mut first = Some(self.with_id(headers));
        let mut rest = body;
        loop {
            let mut headers = first.take().unwrap_or_default();
            let overhead = Packet { code: op::PUT, connect: None, headers: headers.clone() }.encode().len() + 3;
            let cap = self
                .peer_max
                .checked_sub(overhead)
                .filter(|c| *c > 0)
                .ok_or_else(|| PushError::Protocol("headers do not fit into one packet".into()))?;
            let n = rest.len().min(cap);
            let fin = n == rest.len();
            let (chunk, tail) = rest.split_at(n);
            rest = tail;
            headers.push(if fin { Header::EndOfBody(chunk.to_vec()) } else { Header::Body(chunk.to_vec()) });
            let code = if fin { op::PUT_FINAL } else { op::PUT };
            write_packet(&mut self.stream, &Packet { code, connect: None, headers }).await?;
            let resp = read_response(&mut self.stream, false).await?;
            match (fin, resp.code) {
                (true, rsp::SUCCESS) => return Ok(resp.headers),
                (false, rsp::CONTINUE) => {}
                (_, c) => return Err(PushError::Refused(c)),
            }
        }
    }

    /// SETPATH: `None` with `up` to the parent, `Some("")` to the root,
    /// `Some(name)` into a folder (never created).
    pub async fn setpath(&mut self, name: Option<&str>, up: bool) -> Result<(), PushError> {
        let mut headers = self.with_id(vec![]);
        if let Some(n) = name {
            headers.push(Header::Name(n.to_string()));
        }
        let mut raw = Packet { code: op::SETPATH, connect: None, headers }.encode();
        // Flags (bit 0: back up a level, bit 1: do not create), constants.
        let flags = 0x02 | u8::from(up);
        raw.splice(3..3, [flags, 0]);
        let len = raw.len() as u16;
        raw[1..3].copy_from_slice(&len.to_be_bytes());
        self.stream.write_all(&raw).await?;
        self.stream.flush().await?;
        let resp = read_response(&mut self.stream, false).await?;
        if resp.code != rsp::SUCCESS {
            return Err(PushError::Refused(resp.code));
        }
        Ok(())
    }

    /// DISCONNECT; ignores errors and EOF.
    pub async fn disconnect(mut self) {
        let bye = Packet {
            code: op::DISCONNECT,
            connect: None,
            headers: self.with_id(vec![]),
        };
        if write_packet(&mut self.stream, &bye).await.is_ok() {
            let _ = read_response(&mut self.stream, false).await;
        }
    }
}

/// Connects, pushes one object, disconnects.
pub async fn push<S, R>(
    stream: S,
    name: &str,
    mime: Option<&str>,
    length: u64,
    data: R,
    progress: impl FnMut(u64),
) -> Result<(), PushError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    R: AsyncRead + Unpin,
{
    let mut c = Client::connect(stream, false).await?;
    c.put(name, mime, length, data, progress).await?;
    c.disconnect().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll};

    #[derive(Clone, Default)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    impl AsyncWrite for SharedBuf {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            b: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.0.lock().unwrap().extend_from_slice(b);
            Poll::Ready(Ok(b.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[derive(Default)]
    struct Test {
        refuse: bool,
        offers: Vec<Offer>,
        outs: Vec<SharedBuf>,
        progress: Vec<u64>,
        finished: Vec<bool>,
    }

    impl PushHandler for Test {
        type Out = SharedBuf;
        async fn offer(&mut self, o: &Offer) -> Option<SharedBuf> {
            self.offers.push(o.clone());
            if self.refuse {
                return None;
            }
            let b = SharedBuf::default();
            self.outs.push(b.clone());
            Some(b)
        }
        fn progress(&mut self, w: u64) {
            self.progress.push(w);
        }
        async fn finished(&mut self, ok: bool) {
            self.finished.push(ok);
        }
    }

    fn pkt(code: u8, headers: Vec<Header>) -> Packet {
        Packet {
            code,
            connect: None,
            headers,
        }
    }

    fn connect_req() -> Packet {
        Packet {
            code: op::CONNECT,
            connect: Some((0x10, 0, MAX_PACKET)),
            headers: vec![],
        }
    }

    #[tokio::test]
    async fn roundtrip() {
        let c = connect_req();
        let mut cur = &c.encode()[..];
        assert_eq!(read_request(&mut cur).await.unwrap(), Some(c));

        let p = pkt(
            op::PUT,
            vec![
                Header::Name("Grüße.txt".into()),
                Header::Type("text/plain".into()),
                Header::Length(5),
                Header::Body(b"hello".to_vec()),
            ],
        );
        let mut cur = &p.encode()[..];
        assert_eq!(read_request(&mut cur).await.unwrap(), Some(p));

        let r = Packet {
            code: rsp::SUCCESS,
            connect: Some((0x10, 0, 1000)),
            headers: vec![Header::ConnectionId(7), Header::Other(0x44, b"x".to_vec())],
        };
        let mut cur = &r.encode()[..];
        assert_eq!(read_response(&mut cur, true).await.unwrap(), r);
    }

    #[test]
    fn exact_bytes() {
        assert_eq!(
            connect_req().encode(),
            [0x80, 0x00, 0x07, 0x10, 0x00, 0xFF, 0xFF]
        );
        assert_eq!(
            pkt(op::PUT, vec![Header::Name("a".into())]).encode()[3..],
            [0x01, 0x00, 0x07, 0x00, 0x61, 0x00, 0x00]
        );
    }

    #[tokio::test]
    async fn push_roundtrip() {
        let data: Vec<u8> = (0..100_000u32).map(|i| (i * 7 + i / 251) as u8).collect();
        let (a, b) = tokio::io::duplex(4096);
        let mut h = Test::default();
        let mut prog = Vec::new();
        let (srv, cli) = tokio::join!(
            serve(b, &mut h, false),
            push(a, "f.bin", Some("image/jpeg"), data.len() as u64, &data[..], |n| prog
                .push(n))
        );
        srv.unwrap();
        cli.unwrap();
        assert_eq!(
            h.offers,
            [Offer {
                name: "f.bin".into(),
                mime: Some("image/jpeg".into()),
                length: Some(100_000)
            }]
        );
        assert_eq!(*h.outs[0].0.lock().unwrap(), data);
        assert_eq!(h.finished, [true]);
        assert!(h.progress.windows(2).all(|w| w[0] <= w[1]));
        assert_eq!(*h.progress.last().unwrap(), 100_000);
        assert!(prog.windows(2).all(|w| w[0] <= w[1]));
        assert_eq!(*prog.last().unwrap(), 100_000);
    }

    #[tokio::test]
    async fn push_empty() {
        let (a, b) = tokio::io::duplex(4096);
        let mut h = Test::default();
        let (srv, cli) = tokio::join!(
            serve(b, &mut h, false),
            push(a, "empty", None, 0, &b""[..], |_| {})
        );
        srv.unwrap();
        cli.unwrap();
        assert_eq!(h.offers.len(), 1);
        assert_eq!(h.offers[0].name, "empty");
        assert_eq!(h.finished, [true]);
        assert!(h.outs[0].0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn refused() {
        let (a, b) = tokio::io::duplex(4096);
        let mut h = Test {
            refuse: true,
            ..Default::default()
        };
        let (srv, cli) = tokio::join!(
            serve(b, &mut h, false),
            push(a, "x", None, 3, &b"abc"[..], |_| {})
        );
        assert!(srv.is_ok());
        assert!(matches!(cli, Err(PushError::Refused(0xC3))));
        assert_eq!(h.offers.len(), 1);
        assert!(h.finished.is_empty());
    }

    #[tokio::test]
    async fn peer_drops() {
        let (mut a, b) = tokio::io::duplex(4096);
        let mut h = Test::default();
        let cli = async move {
            write_packet(&mut a, &connect_req()).await.unwrap();
            read_response(&mut a, true).await.unwrap();
            let p = pkt(
                op::PUT,
                vec![Header::Name("x".into()), Header::Body(vec![1; 10])],
            );
            write_packet(&mut a, &p).await.unwrap();
            assert_eq!(read_response(&mut a, false).await.unwrap().code, rsp::CONTINUE);
        };
        let (srv, ()) = tokio::join!(serve(b, &mut h, false), cli);
        srv.unwrap();
        assert_eq!(h.finished, [false]);
        assert_eq!(h.progress, [10]);
    }

    #[tokio::test]
    async fn two_objects() {
        let (mut a, b) = tokio::io::duplex(4096);
        let mut h = Test::default();
        let cli = async move {
            write_packet(&mut a, &connect_req()).await.unwrap();
            read_response(&mut a, true).await.unwrap();
            for (n, body) in [("one", &b"111"[..]), ("two", &b"22"[..])] {
                let p = pkt(
                    op::PUT_FINAL,
                    vec![Header::Name(n.into()), Header::EndOfBody(body.to_vec())],
                );
                write_packet(&mut a, &p).await.unwrap();
                assert_eq!(read_response(&mut a, false).await.unwrap().code, rsp::SUCCESS);
            }
            write_packet(&mut a, &pkt(op::DISCONNECT, vec![])).await.unwrap();
            assert_eq!(read_response(&mut a, false).await.unwrap().code, rsp::SUCCESS);
        };
        let (srv, ()) = tokio::join!(serve(b, &mut h, false), cli);
        srv.unwrap();
        assert_eq!(h.offers.len(), 2);
        assert_eq!(*h.outs[0].0.lock().unwrap(), b"111");
        assert_eq!(*h.outs[1].0.lock().unwrap(), b"22");
        assert_eq!(h.finished, [true, true]);
    }

    #[tokio::test]
    async fn two_files_one_client() {
        let (a, b) = tokio::io::duplex(4096);
        let mut h = Test::default();
        let big = vec![9u8; 20_000];
        let cli = async {
            let mut c = Client::connect(a, false).await.unwrap();
            c.put("a", None, 3, &b"abc"[..], |_| {}).await.unwrap();
            c.put("b", Some("text/plain"), 20_000, &big[..], |_| {})
                .await
                .unwrap();
            c.disconnect().await;
        };
        let (srv, ()) = tokio::join!(serve(b, &mut h, false), cli);
        srv.unwrap();
        assert_eq!(h.offers.len(), 2);
        assert_eq!(*h.outs[0].0.lock().unwrap(), b"abc");
        assert_eq!(*h.outs[1].0.lock().unwrap(), big);
        assert_eq!(h.finished, [true, true]);
    }

    #[tokio::test]
    async fn malformed() {
        let mut cur = &[0x82u8, 0x00, 0x02][..];
        let e = read_request(&mut cur).await.unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        // Header running past the packet.
        let mut cur = &[0x82u8, 0x00, 0x06, 0x01, 0x00, 0x20][..];
        let e = read_request(&mut cur).await.unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    }

    /// Fails writes after `limit` bytes.
    struct Failing {
        limit: usize,
        written: usize,
    }
    impl AsyncWrite for Failing {
        fn poll_write(mut self: Pin<&mut Self>, _: &mut Context<'_>, b: &[u8]) -> Poll<io::Result<usize>> {
            if self.written + b.len() > self.limit {
                return Poll::Ready(Err(io::Error::other("disk full")));
            }
            self.written += b.len();
            Poll::Ready(Ok(b.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
    struct FailingHandler {
        finished: Vec<bool>,
    }
    impl PushHandler for FailingHandler {
        type Out = Failing;
        async fn offer(&mut self, _: &Offer) -> Option<Failing> {
            Some(Failing { limit: 50_000, written: 0 })
        }
        fn progress(&mut self, _: u64) {}
        async fn finished(&mut self, ok: bool) {
            self.finished.push(ok);
        }
    }

    fn srm_of(p: &Packet) -> bool {
        has_one_byte(&p.headers, hid::SRM, SRM_ENABLE)
    }

    #[tokio::test]
    async fn srm_server_answers_only_first_and_final() {
        let (mut a, b) = tokio::io::duplex(1 << 20);
        let mut h = Test::default();
        let cli = async move {
            write_packet(&mut a, &connect_req()).await.unwrap();
            let r = read_response(&mut a, true).await.unwrap();
            assert_eq!(r.code, rsp::SUCCESS);
            let first = pkt(op::PUT, vec![srm_header(), Header::Name("x".into()), Header::Body(vec![1; 100])]);
            write_packet(&mut a, &first).await.unwrap();
            let r = read_response(&mut a, false).await.unwrap();
            assert_eq!(r.code, rsp::CONTINUE);
            assert!(srm_of(&r), "server confirms SRM");
            // No responses for these until the final one.
            for _ in 0..3 {
                write_packet(&mut a, &pkt(op::PUT, vec![Header::Body(vec![2; 100])])).await.unwrap();
            }
            write_packet(&mut a, &pkt(op::PUT_FINAL, vec![Header::EndOfBody(vec![3; 10])])).await.unwrap();
            let r = read_response(&mut a, false).await.unwrap();
            assert_eq!(r.code, rsp::SUCCESS);
            // The next object without SRM: answered packet by packet.
            write_packet(&mut a, &pkt(op::PUT, vec![Header::Name("y".into()), Header::Body(vec![4; 10])])).await.unwrap();
            let r = read_response(&mut a, false).await.unwrap();
            assert_eq!((r.code, srm_of(&r)), (rsp::CONTINUE, false));
            write_packet(&mut a, &pkt(op::PUT, vec![Header::Body(vec![5; 10])])).await.unwrap();
            assert_eq!(read_response(&mut a, false).await.unwrap().code, rsp::CONTINUE);
            write_packet(&mut a, &pkt(op::PUT_FINAL, vec![Header::EndOfBody(vec![])])).await.unwrap();
            assert_eq!(read_response(&mut a, false).await.unwrap().code, rsp::SUCCESS);
            write_packet(&mut a, &pkt(op::DISCONNECT, vec![])).await.unwrap();
            assert_eq!(read_response(&mut a, false).await.unwrap().code, rsp::SUCCESS);
        };
        let (srv, ()) = tokio::join!(serve(b, &mut h, true), cli);
        srv.unwrap();
        assert_eq!(h.finished, [true, true]);
        assert_eq!(h.outs[0].0.lock().unwrap().len(), 410);
    }

    #[tokio::test]
    async fn srm_push_roundtrip() {
        let data: Vec<u8> = (0..300_000u32).map(|i| (i % 253) as u8).collect();
        let (a, b) = tokio::io::duplex(4096);
        let mut h = Test::default();
        let d = data.clone();
        let cli = async move {
            let mut c = Client::connect(a, true).await.unwrap();
            let mut last = 0;
            c.put("big.bin", None, d.len() as u64, &d[..], |n| last = n).await.unwrap();
            assert_eq!(last, d.len() as u64);
            c.disconnect().await;
        };
        let (srv, ()) = tokio::join!(serve(b, &mut h, true), cli);
        srv.unwrap();
        assert_eq!(*h.outs[0].0.lock().unwrap(), data);
        assert_eq!(h.finished, [true]);
    }

    #[tokio::test]
    async fn srm_refused_by_server_falls_back() {
        let data = vec![9u8; 200_000];
        let (a, b) = tokio::io::duplex(4096);
        let mut h = Test::default();
        let d = data.clone();
        let cli = async move {
            let mut c = Client::connect(a, true).await.unwrap();
            c.put("f", None, d.len() as u64, &d[..], |_| {}).await.unwrap();
            c.disconnect().await;
        };
        let (srv, ()) = tokio::join!(serve(b, &mut h, false), cli);
        srv.unwrap();
        assert_eq!(h.outs[0].0.lock().unwrap().len(), data.len());
    }

    #[tokio::test]
    async fn srm_error_mid_transfer_reaches_client() {
        let data = vec![7u8; 1_000_000];
        let (a, b) = tokio::io::duplex(1 << 16);
        let mut h = FailingHandler { finished: vec![] };
        let cli = async move {
            let mut c = Client::connect(a, true).await.unwrap();
            let r = c.put("f", None, data.len() as u64, &data[..], |_| {}).await;
            assert!(matches!(r, Err(PushError::Refused(rsp::INTERNAL_SERVER_ERROR))), "{r:?}");
        };
        let (srv, ()) = tokio::join!(serve(b, &mut h, true), cli);
        srv.unwrap();
        assert_eq!(h.finished, [false]);
    }
}
