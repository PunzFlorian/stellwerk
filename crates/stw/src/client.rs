//! One async function per stellwerkd endpoint, over the daemon's Unix socket.

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::{RequestBuilder, Response, StatusCode, Url};
use serde::de::DeserializeOwned;
use stellwerk_proto as proto;

/// Longest [`Client::boards`] waits for the answer.
const LIST_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub enum Error {
    /// The daemon answered with an error. An answer that cannot be read as what the
    /// endpoint returns gets the code `http`.
    Api(proto::ErrorBody),
    /// Nothing accepted the connection on this socket: no daemon, or the wrong path.
    Unreachable(PathBuf),
    /// No complete answer: the connection broke or the time ran out. The request may
    /// have taken effect.
    Http(reqwest::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Api(b) => f.write_str(&b.message),
            Error::Unreachable(p) => write!(
                f,
                "stellwerkd not reachable at {} (is it running? set STELLWERK_SOCKET to use another socket)",
                p.display()
            ),
            Error::Http(e) => {
                write!(f, "stellwerkd: {e}")?;
                let mut source = std::error::Error::source(e);
                while let Some(s) = source {
                    write!(f, ": {s}")?;
                    source = s.source();
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for Error {}

impl From<reqwest::Error> for Error {
    fn from(e: reqwest::Error) -> Self {
        Error::Http(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// Serial output from one read.
#[derive(Debug, PartialEq, Eq)]
pub struct Serial {
    /// Offset of the first byte of `data`.
    pub start: u64,
    /// The `since` for the next read.
    pub next: u64,
    pub data: Vec<u8>,
}

/// A claim that waits in line. After `Granted`, renew the lease before dropping this:
/// until then, the daemon releases it when the connection closes.
pub struct Line {
    resp: Response,
    buf: Vec<u8>,
}

impl Line {
    /// The next event; `Failed` is returned as an error.
    pub async fn next(&mut self) -> Result<proto::LineEvent> {
        let end = loop {
            if let Some(i) = self.buf.iter().position(|b| *b == b'\n') {
                break i;
            }
            match self.resp.chunk().await? {
                Some(c) => self.buf.extend_from_slice(&c),
                None => return Err(generic("stellwerkd ended the wait".into())),
            }
        };
        let line: Vec<u8> = self.buf.drain(..=end).collect();
        match parse(&line)? {
            proto::LineEvent::Failed(e) => Err(Error::Api(e)),
            event => Ok(event),
        }
    }
}

#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    socket: PathBuf,
}

impl Client {
    /// Only [`Client::boards`] has a timeout. A flash and a serial long-poll take long, a
    /// reset or serial write can queue behind a flash, and a claim or renew that timed
    /// out here could still be granted.
    pub fn new(socket: PathBuf) -> Result<Self> {
        let http = reqwest::Client::builder()
            .unix_socket(socket.clone())
            .build()?;
        Ok(Self { http, socket })
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    pub async fn boards(&self) -> Result<Vec<proto::Board>> {
        let url = Url::parse("http://stellwerk/boards").expect("static url");
        json(self.send(self.http.get(url).timeout(LIST_TIMEOUT)).await?).await
    }

    pub async fn attach(&self, id: &str) -> Result<()> {
        self.send(self.http.post(url(id, "attach"))).await.map(drop)
    }

    pub async fn detach(&self, id: &str) -> Result<()> {
        self.send(self.http.post(url(id, "detach"))).await.map(drop)
    }

    pub async fn claim(&self, id: &str, req: &proto::ClaimRequest) -> Result<proto::ClaimResponse> {
        let r = self.http.post(url(id, "lease")).json(req);
        json(self.send(r).await?).await
    }

    /// Like [`Client::claim`], but waits in line while the board is busy, at most
    /// `limit_secs`. Dropping the [`Line`] leaves the line.
    pub async fn wait_in_line(
        &self,
        id: &str,
        req: &proto::ClaimRequest,
        limit_secs: Option<u64>,
    ) -> Result<Line> {
        let mut u = url(id, "line");
        if let Some(s) = limit_secs {
            u.set_query(Some(&format!("limit_secs={s}")));
        }
        let resp = self.send(self.http.post(u).json(req)).await?;
        Ok(Line { resp, buf: vec![] })
    }

    /// How the wait `id` stands, see [`proto::LineEvent::Waiting`].
    pub async fn wait(&self, id: &str) -> Result<proto::Wait> {
        json(self.send(self.http.get(path(&["waits", id]))).await?).await
    }

    pub async fn renew(&self, id: &str, token: &str, ttl_secs: u64) -> Result<proto::LeaseInfo> {
        let r = self.http.put(url(id, "lease")).bearer_auth(token);
        let r = r.json(&proto::RenewRequest { ttl_secs });
        json(self.send(r).await?).await
    }

    pub async fn release(&self, id: &str, token: &str) -> Result<()> {
        let r = self.http.delete(url(id, "lease")).bearer_auth(token);
        self.send(r).await.map(drop)
    }

    /// The request's paths must be absolute. Returns what the daemon has to say about a
    /// flash that succeeded.
    pub async fn flash(
        &self,
        id: &str,
        token: &str,
        req: &proto::FlashRequest,
    ) -> Result<Option<String>> {
        let r = self
            .http
            .post(url(id, "flash"))
            .bearer_auth(token)
            .json(req);
        let resp = self.send(r).await?;
        if resp.status() == StatusCode::NO_CONTENT {
            return Ok(None);
        }
        json::<proto::FlashResponse>(resp)
            .await
            .map(|r| Some(r.note))
    }

    pub async fn reset(&self, id: &str, token: &str) -> Result<()> {
        let r = self.http.post(url(id, "reset")).bearer_auth(token);
        self.send(r).await.map(drop)
    }

    /// Serial output from offset `since`, waiting up to `wait_ms` (the daemon caps it
    /// at 25 s) if there is none yet. A token is needed only under a private lease.
    pub async fn read_serial(
        &self,
        id: &str,
        token: Option<&str>,
        since: u64,
        wait_ms: u64,
    ) -> Result<Serial> {
        let mut u = url(id, "serial");
        u.set_query(Some(&format!("since={since}&wait_ms={wait_ms}")));
        let mut r = self.http.get(u);
        if let Some(t) = token {
            r = r.bearer_auth(t);
        }
        let resp = self.send(r).await?;
        let header = |name| {
            resp.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse().ok())
                .ok_or_else(|| generic(format!("serial read: missing header {name}")))
        };
        let (start, next) = (
            header(proto::SERIAL_START_HEADER)?,
            header(proto::SERIAL_NEXT_HEADER)?,
        );
        let data = resp.bytes().await?.to_vec();
        Ok(Serial { start, next, data })
    }

    pub async fn write_serial(&self, id: &str, token: &str, data: Vec<u8>) -> Result<()> {
        let r = self
            .http
            .post(url(id, "serial"))
            .bearer_auth(token)
            .body(data);
        self.send(r).await.map(drop)
    }
}

/// `/boards/{id}/{tail}`
fn url(id: &str, tail: &str) -> Url {
    path(&["boards", id, tail])
}

/// A URL path, with each segment percent-encoded.
fn path(segments: &[&str]) -> Url {
    let mut u = Url::parse("http://stellwerk").expect("static url");
    u.path_segments_mut()
        .expect("http url has a path")
        .extend(segments);
    u
}

impl Client {
    /// Send `req`; turn a non-success answer into [`Error::Api`].
    async fn send(&self, req: RequestBuilder) -> Result<Response> {
        let resp = req.send().await.map_err(|e| match e.is_connect() {
            true => Error::Unreachable(self.socket.clone()),
            false => Error::Http(e),
        })?;
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        let body = resp.bytes().await?;
        Err(serde_json::from_slice(&body)
            .map(Error::Api)
            .unwrap_or_else(|_| {
                generic(format!(
                    "stellwerkd answered {status}: {}",
                    String::from_utf8_lossy(&body).trim()
                ))
            }))
    }
}

/// Not `Response::json`: its error does not tell a lost connection from a bad body.
async fn json<T: DeserializeOwned>(resp: Response) -> Result<T> {
    parse(&resp.bytes().await?)
}

fn parse<T: DeserializeOwned>(body: &[u8]) -> Result<T> {
    serde_json::from_slice(body)
        .map_err(|e| generic(format!("unexpected answer from stellwerkd: {e}")))
}

fn generic(message: String) -> Error {
    Error::Api(proto::ErrorBody {
        code: "http".into(),
        message,
        lease: None,
    })
}
