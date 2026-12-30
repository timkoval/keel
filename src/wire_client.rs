//! Shared blocking wire v8 client for the TUI and firmware fetcher.
//! Supports local Unix sockets and remote postcard-over-TCP/TLS with TAG_AUTH.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use keel_wire::{AuthOk, AuthRequest, ProtoError, Request, Response};

use crate::db::{Error, Result};

const TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

pub enum ClientStream {
    Unix(UnixStream),
    Tcp(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl ClientStream {
    fn set_read_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        match self {
            ClientStream::Unix(stream) => stream.set_read_timeout(timeout),
            ClientStream::Tcp(stream) => stream.set_read_timeout(timeout),
            ClientStream::Tls(stream) => stream.sock.set_read_timeout(timeout),
        }
    }

    fn set_write_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        match self {
            ClientStream::Unix(stream) => stream.set_write_timeout(timeout),
            ClientStream::Tcp(stream) => stream.set_write_timeout(timeout),
            ClientStream::Tls(stream) => stream.sock.set_write_timeout(timeout),
        }
    }
}

impl Read for ClientStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            ClientStream::Unix(stream) => stream.read(buf),
            ClientStream::Tcp(stream) => stream.read(buf),
            ClientStream::Tls(stream) => stream.read(buf),
        }
    }
}

impl Write for ClientStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            ClientStream::Unix(stream) => stream.write(buf),
            ClientStream::Tcp(stream) => stream.write(buf),
            ClientStream::Tls(stream) => stream.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            ClientStream::Unix(stream) => stream.flush(),
            ClientStream::Tcp(stream) => stream.flush(),
            ClientStream::Tls(stream) => stream.flush(),
        }
    }
}

pub struct WireClient {
    stream: ClientStream,
    next: u32,
    pub broken: bool,
    pub auth: Option<AuthOk>,
    pub remote: bool,
}

impl std::fmt::Debug for WireClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WireClient")
            .field("remote", &self.remote)
            .field("broken", &self.broken)
            .finish()
    }
}

impl WireClient {
    pub fn connect_unix(path: &Path) -> Result<Self> {
        let stream = UnixStream::connect(path)?;
        Ok(Self {
            stream: ClientStream::Unix(stream),
            next: 1,
            broken: false,
            auth: None,
            remote: false,
        })
    }

    pub fn connect_remote(url: &str, token: &str, client_label: &str) -> Result<Self> {
        let url = url.trim();
        let (tls, rest) = if let Some(rest) = url.strip_prefix("tls://") {
            (true, rest)
        } else if let Some(rest) = url.strip_prefix("tcp://") {
            (false, rest)
        } else {
            return Err(Error::Invalid(
                "wire URL must start with tls:// or tcp://".into(),
            ));
        };
        let rest = rest.trim_end_matches('/');
        let Some((host, port_s)) = rest.rsplit_once(':') else {
            return Err(Error::Invalid("wire URL must be host:port".into()));
        };
        let port: u16 = port_s
            .parse()
            .map_err(|_| Error::Invalid("wire URL port is not a number".into()))?;
        if host.is_empty() {
            return Err(Error::Invalid("wire URL host is empty".into()));
        }
        let sock = TcpStream::connect((host, port))
            .map_err(|err| Error::Invalid(format!("connect {host}:{port}: {err}")))?;
        sock.set_read_timeout(Some(TCP_CONNECT_TIMEOUT))?;
        sock.set_write_timeout(Some(TCP_CONNECT_TIMEOUT))?;
        let stream = if tls {
            let mut roots = rustls::RootCertStore::empty();
            let native = rustls_native_certs::load_native_certs();
            let mut native_any = false;
            for cert in native.certs {
                if roots.add(cert).is_ok() {
                    native_any = true;
                }
            }
            if !native_any {
                roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            } else {
                roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            }
            let config = rustls::ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth();
            let server_name = rustls::pki_types::ServerName::try_from(host.to_string())
                .map_err(|_| Error::Invalid(format!("bad TLS server name {host}")))?;
            let conn = rustls::ClientConnection::new(Arc::new(config), server_name)
                .map_err(|err| Error::Invalid(format!("tls client: {err}")))?;
            ClientStream::Tls(Box::new(rustls::StreamOwned::new(conn, sock)))
        } else {
            ClientStream::Tcp(sock)
        };
        let mut client = Self {
            stream,
            next: 1,
            broken: false,
            auth: None,
            remote: true,
        };
        let auth_req = AuthRequest {
            token: token.to_string(),
            client: client_label.to_string(),
        };
        let corr = client.next;
        client.next = client.next.wrapping_add(1).max(1);
        keel_wire::write_message(
            &mut client.stream,
            keel_wire::TAG_AUTH,
            corr,
            &auth_req,
        )
        .map_err(|err| Error::Invalid(format!("send auth: {err}")))?;
        let (header, payload) = keel_wire::read_raw(&mut client.stream, None)
            .map_err(|err| Error::Invalid(format!("read auth: {err:?}")))?;
        if header.corr != corr {
            return Err(Error::Invalid("auth correlation mismatch".into()));
        }
        match header.tag {
            keel_wire::TAG_AUTH_OK => {
                let ok: AuthOk = keel_wire::decode_auth_ok(&payload)
                    .map_err(|err| Error::Invalid(format!("auth decode: {err}")))?;
                if ok.wire_version != keel_wire::VERSION {
                    return Err(Error::Invalid(format!(
                        "wire version {} is not {}",
                        ok.wire_version,
                        keel_wire::VERSION
                    )));
                }
                client.auth = Some(ok);
                Ok(client)
            }
            keel_wire::TAG_ERROR => {
                let err: ProtoError = keel_wire::decode_error(&payload)
                    .map_err(|err| Error::Invalid(format!("auth error decode: {err}")))?;
                Err(Error::Invalid(err.message()))
            }
            tag => Err(Error::Invalid(format!("unexpected auth tag {tag}"))),
        }
    }

    pub fn set_timeouts(&self, read: Option<Duration>, write: Option<Duration>) -> Result<()> {
        if let Err(err) = self.stream.set_read_timeout(read) {
            return Err(Error::Io(err));
        }
        if let Err(err) = self.stream.set_write_timeout(write) {
            return Err(Error::Io(err));
        }
        Ok(())
    }

    pub fn call(&mut self, request: &Request, timeout: Duration) -> Result<Response> {
        self.broken = false;
        if let Err(err) = self.stream.set_read_timeout(Some(timeout)) {
            self.broken = true;
            return Err(Error::Io(err));
        }
        if let Err(err) = self.stream.set_write_timeout(Some(Duration::from_secs(30))) {
            self.broken = true;
            return Err(Error::Io(err));
        }
        let corr = self.next;
        self.next = self.next.wrapping_add(1).max(1);
        if let Err(err) = keel_wire::write_message(
            &mut self.stream,
            keel_wire::TAG_REQUEST,
            corr,
            request,
        ) {
            self.broken = true;
            return Err(err.into());
        }
        let (header, payload) = match keel_wire::read_raw(&mut self.stream, None) {
            Ok(frame) => frame,
            Err(err) => {
                self.broken = true;
                return Err(frame_error(err));
            }
        };
        if header.corr != corr {
            self.broken = true;
            return Err(Error::Invalid("frame correlation mismatch".into()));
        }
        match header.tag {
            keel_wire::TAG_RESPONSE => match keel_wire::decode_response(&payload) {
                Ok(response) => Ok(response),
                Err(err) => {
                    self.broken = true;
                    Err(Error::Invalid(format!("frame did not decode: {err}")))
                }
            },
            keel_wire::TAG_ERROR => {
                let err = keel_wire::decode_error(&payload)
                    .map_err(|err| Error::Invalid(format!("frame did not decode: {err}")))?;
                if matches!(err, ProtoError::UnknownVersion(_) | ProtoError::TooLarge(_)) {
                    self.broken = true;
                }
                Err(Error::Invalid(err.message()))
            }
            tag => {
                self.broken = true;
                Err(Error::Invalid(format!("frame tag {tag}")))
            }
        }
    }

    pub fn ping(&mut self, timeout: Duration) -> Result<()> {
        match self.call(&Request::Ping, timeout)? {
            Response::Pong => Ok(()),
            _ => Err(Error::Invalid("ping did not return pong".into())),
        }
    }
}

fn frame_error(err: keel_wire::ReadError) -> Error {
    match err {
        keel_wire::ReadError::BadMagic => {
            Error::Invalid("peer does not speak the board frame".into())
        }
        keel_wire::ReadError::UnknownVersion(version) => {
            Error::Invalid(format!("frame version {version} is not {}", keel_wire::VERSION))
        }
        keel_wire::ReadError::TooLarge(len) => Error::Invalid(format!("frame is {len} bytes")),
        keel_wire::ReadError::Decode(message) => {
            Error::Invalid(format!("frame did not decode: {message}"))
        }
        keel_wire::ReadError::Io(err) => Error::Io(err),
    }
}
