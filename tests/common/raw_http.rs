//! HTTP/1.1 by hand, so that no library hides or corrects what was sent.

use std::fmt;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};

/// How a message says where its body ends.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Framing {
    /// It says nothing, so there is no body.
    None,
    Length,
    /// Chunks of this many bytes, the first with an extension that nobody knows.
    Chunked(usize),
    /// The reply ends when the server hangs up.
    UntilClose,
}

#[derive(Clone, PartialEq)]
pub struct Message {
    /// The request line or the status line.
    pub start: String,
    pub headers: Headers,
    pub body: Vec<u8>,
    /// Headers that follow the last chunk.
    pub trailers: Headers,
}

pub type Headers = Vec<(String, Vec<u8>)>;

impl Message {
    pub fn encode(&self, framing: Framing) -> Vec<u8> {
        let mut out = format!("{}\r\n", self.start).into_bytes();
        for (name, value) in &self.headers {
            out.extend([name.as_bytes(), b": ", value, b"\r\n"].concat());
        }
        match framing {
            Framing::None => out.extend(b"\r\n"),
            Framing::UntilClose => out.extend([b"\r\n", &self.body[..]].concat()),
            Framing::Length => {
                out.extend(format!("content-length: {}\r\n\r\n", self.body.len()).bytes());
                out.extend(&self.body);
            }
            Framing::Chunked(size) => {
                out.extend(b"transfer-encoding: chunked\r\n\r\n");
                for (n, chunk) in self.body.chunks(size).enumerate() {
                    let extension = if n == 0 { ";of=no-interest" } else { "" };
                    out.extend(format!("{:x}{extension}\r\n", chunk.len()).bytes());
                    out.extend([chunk, b"\r\n"].concat());
                }
                out.extend(b"0\r\n");
                for (name, value) in &self.trailers {
                    out.extend([name.as_bytes(), b": ", value, b"\r\n"].concat());
                }
                out.extend(b"\r\n");
            }
        }
        out
    }

    /// Reads one message, or `None` if the other side closed the connection.
    /// `bodiless` is for replies that describe a body without carrying it.
    pub async fn read(
        stream: &mut BufReader<impl AsyncRead + Unpin>,
        bodiless: impl FnOnce(&str) -> bool,
    ) -> Option<Self> {
        let start = String::from_utf8(read_line(stream).await?).unwrap();
        let mut message = Self {
            start,
            headers: read_headers(stream).await?,
            body: Vec::new(),
            trailers: Vec::new(),
        };
        if bodiless(&message.start) {
            return Some(message);
        }
        if message.header("transfer-encoding").is_some() {
            loop {
                let size = String::from_utf8(read_line(stream).await?).unwrap();
                let size = size.split(';').next().unwrap();
                let size = usize::from_str_radix(size, 16).unwrap();
                if size == 0 {
                    message.trailers = read_headers(stream).await?;
                    return Some(message);
                }
                let mut chunk = vec![0; size];
                stream.read_exact(&mut chunk).await.ok()?;
                message.body.extend(chunk);
                assert_eq!(read_line(stream).await?, b"");
            }
        }
        if let Some(length) = message.header("content-length") {
            let length = std::str::from_utf8(length).unwrap().parse().unwrap();
            message.body.resize(length, 0);
            stream.read_exact(&mut message.body).await.ok()?;
        } else if message.start.starts_with("HTTP/") {
            stream.read_to_end(&mut message.body).await.ok()?;
        }
        Some(message)
    }

    pub fn header(&self, name: &str) -> Option<&[u8]> {
        let mut headers = self.headers.iter();
        let (_, value) = headers.find(|(known, _)| known.eq_ignore_ascii_case(name))?;
        Some(value)
    }
}

async fn read_headers(stream: &mut BufReader<impl AsyncRead + Unpin>) -> Option<Headers> {
    let mut headers = Vec::new();
    loop {
        let line = read_line(stream).await?;
        if line.is_empty() {
            return Some(headers);
        }
        let colon = line.iter().position(|byte| *byte == b':').unwrap();
        let name = String::from_utf8(line[..colon].to_vec()).unwrap();
        headers.push((name, line[colon + 1..].trim_ascii().to_vec()));
    }
}

async fn read_line(stream: &mut BufReader<impl AsyncRead + Unpin>) -> Option<Vec<u8>> {
    let mut line = Vec::new();
    stream.read_until(b'\n', &mut line).await.ok()?;
    line.strip_suffix(b"\r\n").map(<[u8]>::to_vec)
}

impl fmt::Debug for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "{}", self.start)?;
        for (name, value) in self.headers.iter().chain(&self.trailers) {
            writeln!(f, "  {name}: {}", value.escape_ascii())?;
        }
        let shown = &self.body[..self.body.len().min(80)];
        write!(f, "  {} bytes: {}", self.body.len(), shown.escape_ascii())
    }
}
