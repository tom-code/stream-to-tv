//! A minimal HTTP/1.1 client, just enough to talk to UPnP devices on the LAN:
//! fetch device descriptions and post SOAP control requests.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Url {
    pub host: String,
    pub port: u16,
    /// Path plus query, always starting with `/`.
    pub path: String,
}

impl Url {
    pub fn parse(s: &str) -> Result<Url> {
        let rest = s
            .trim()
            .strip_prefix("http://")
            .with_context(|| format!("not an http:// URL: {s}"))?;
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        let (host, port) = match authority.rsplit_once(':') {
            Some((h, p)) => (h, p.parse().with_context(|| format!("bad port in {s}"))?),
            None => (authority, 80),
        };
        if host.is_empty() {
            bail!("no host in {s}");
        }
        Ok(Url {
            host: host.to_string(),
            port,
            path: path.to_string(),
        })
    }

    /// Resolves a reference such as a `controlURL`: absolute, `/abs/path` or
    /// relative to this URL's directory.
    pub fn join(&self, rel: &str) -> Result<Url> {
        let rel = rel.trim();
        if rel.starts_with("http://") {
            return Url::parse(rel);
        }
        let path = if rel.starts_with('/') {
            rel.to_string()
        } else {
            let dir = &self.path[..self.path.rfind('/').map_or(0, |i| i + 1)];
            let dir = if dir.is_empty() { "/" } else { dir };
            format!("{dir}{rel}")
        };
        Ok(Url {
            path,
            ..self.clone()
        })
    }
}

impl std::fmt::Display for Url {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "http://{}:{}{}", self.host, self.port, self.path)
    }
}

/// Sends one request and returns (status, body). `Connection: close`, so the
/// body ends at EOF unless the response is chunked.
pub async fn request(
    method: &str,
    url: &Url,
    headers: &[(&str, &str)],
    body: &str,
    timeout: Duration,
) -> Result<(u16, String)> {
    tokio::time::timeout(timeout, request_inner(method, url, headers, body))
        .await
        .with_context(|| format!("{method} {url}: timed out after {}s", timeout.as_secs()))?
}

async fn request_inner(
    method: &str,
    url: &Url,
    headers: &[(&str, &str)],
    body: &str,
) -> Result<(u16, String)> {
    let mut sock = TcpStream::connect((url.host.as_str(), url.port))
        .await
        .with_context(|| format!("connecting to {url}"))?;
    let mut req = format!(
        "{method} {} HTTP/1.1\r\nHost: {}:{}\r\nConnection: close\r\nUser-Agent: stream/{} UPnP/1.0\r\n",
        url.path,
        url.host,
        url.port,
        env!("CARGO_PKG_VERSION")
    );
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if method != "GET" || !body.is_empty() {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req.push_str("\r\n");
    req.push_str(body);
    sock.write_all(req.as_bytes()).await?;
    let mut raw = Vec::new();
    sock.read_to_end(&mut raw)
        .await
        .with_context(|| format!("reading from {url}"))?;
    parse_response(&raw).with_context(|| format!("bad HTTP response from {url}"))
}

fn parse_response(raw: &[u8]) -> Result<(u16, String)> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .context("no end of headers")?;
    let head = String::from_utf8_lossy(&raw[..split]);
    let mut body = &raw[split + 4..];
    let mut lines = head.lines();
    let status: u16 = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .context("no status code")?;
    let mut chunked = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let k = k.trim();
            if k.eq_ignore_ascii_case("transfer-encoding") {
                chunked = v.to_ascii_lowercase().contains("chunked");
            } else if k.eq_ignore_ascii_case("content-length")
                && let Ok(n) = v.trim().parse::<usize>()
            {
                body = &body[..n.min(body.len())];
            }
        }
    }
    let body = if chunked {
        dechunk(body)?
    } else {
        body.to_vec()
    };
    Ok((status, String::from_utf8_lossy(&body).into_owned()))
}

fn dechunk(mut data: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let eol = data
            .windows(2)
            .position(|w| w == b"\r\n")
            .context("truncated chunk size")?;
        let size_line = std::str::from_utf8(&data[..eol])?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16).context("bad chunk size")?;
        data = &data[eol + 2..];
        if size == 0 {
            return Ok(out);
        }
        anyhow::ensure!(data.len() >= size, "truncated chunk");
        out.extend_from_slice(&data[..size]);
        data = data.get(size + 2..).unwrap_or(&[]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        let u = Url::parse("http://192.168.1.50:9197/dmr").unwrap();
        assert_eq!(
            (u.host.as_str(), u.port, u.path.as_str()),
            ("192.168.1.50", 9197, "/dmr")
        );
        assert_eq!(
            Url::parse("http://tv").unwrap().to_string(),
            "http://tv:80/"
        );
        assert!(Url::parse("https://tv/").is_err());
        assert!(Url::parse("http://tv:x/").is_err());

        let base = Url::parse("http://10.0.0.2:7676/smp_2_/desc.xml").unwrap();
        assert_eq!(
            base.join("/upnp/control/AVTransport1").unwrap().to_string(),
            "http://10.0.0.2:7676/upnp/control/AVTransport1"
        );
        assert_eq!(
            base.join("smp_3_").unwrap().to_string(),
            "http://10.0.0.2:7676/smp_2_/smp_3_"
        );
        assert_eq!(
            base.join("http://10.0.0.3:1/x").unwrap().to_string(),
            "http://10.0.0.3:1/x"
        );
        let root = Url::parse("http://h:1").unwrap();
        assert_eq!(root.join("ctl").unwrap().path, "/ctl");
    }

    #[test]
    fn responses() {
        let r = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello world";
        assert_eq!(parse_response(r).unwrap(), (200, "hello".into()));
        let r = b"HTTP/1.1 500 Internal Server Error\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nWiki\r\n6;x=y\r\npedia \r\n0\r\n\r\n";
        assert_eq!(parse_response(r).unwrap(), (500, "Wikipedia ".into()));
        let r = b"HTTP/1.0 404 Not Found\r\n\r\nbody to eof";
        assert_eq!(parse_response(r).unwrap(), (404, "body to eof".into()));
        assert!(parse_response(b"garbage").is_err());
    }
}
