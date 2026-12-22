//! SSDP: answers M-SEARCH discovery and periodically announces the server.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;
use tracing::{debug, info, warn};

use crate::descriptions::{CD_SERVICE, CM_SERVICE, MEDIA_SERVER};

const SSDP_ADDR: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);
const SSDP_PORT: u16 = 1900;
const MAX_AGE: u32 = 1800;
const ANNOUNCE_EVERY: Duration = Duration::from_secs(30);

pub struct Ssdp {
    sock: UdpSocket,
    uuid: String,
    location: String,
    server: String,
}

impl Ssdp {
    pub fn bind(ip: Ipv4Addr, uuid: &str, location: String) -> Result<Arc<Self>> {
        let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        s.set_reuse_address(true)?;
        s.set_reuse_port(true)?;
        s.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, SSDP_PORT).into())
            .context("binding UDP port 1900 for SSDP")?;
        s.join_multicast_v4(&SSDP_ADDR, &ip)
            .context("joining SSDP multicast group")?;
        s.set_multicast_if_v4(&ip)?;
        s.set_multicast_ttl_v4(4)?;
        s.set_multicast_loop_v4(true)?;
        s.set_nonblocking(true)?;
        let sock = UdpSocket::from_std(s.into())?;
        Ok(Arc::new(Ssdp {
            sock,
            uuid: uuid.to_string(),
            location,
            server: format!(
                "{}/1.0 UPnP/1.0 stream/{}",
                std::env::consts::OS,
                env!("CARGO_PKG_VERSION")
            ),
        }))
    }

    /// (NT/ST, USN) pairs this device advertises.
    fn targets(&self) -> Vec<(String, String)> {
        let u = format!("uuid:{}", self.uuid);
        let mut v = vec![
            (
                "upnp:rootdevice".to_string(),
                format!("{u}::upnp:rootdevice"),
            ),
            (u.clone(), u.clone()),
        ];
        for t in [MEDIA_SERVER, CD_SERVICE, CM_SERVICE] {
            v.push((t.to_string(), format!("{u}::{t}")));
        }
        v
    }

    fn notify(&self, nt: &str, usn: &str, alive: bool) -> String {
        if alive {
            format!(
                "NOTIFY * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nCACHE-CONTROL: max-age={MAX_AGE}\r\nLOCATION: {}\r\nNT: {nt}\r\nNTS: ssdp:alive\r\nSERVER: {}\r\nUSN: {usn}\r\n\r\n",
                self.location, self.server
            )
        } else {
            format!(
                "NOTIFY * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nNT: {nt}\r\nNTS: ssdp:byebye\r\nUSN: {usn}\r\n\r\n"
            )
        }
    }

    async fn announce(&self, alive: bool) {
        let dest = SocketAddr::from((SSDP_ADDR, SSDP_PORT));
        for (nt, usn) in self.targets() {
            if let Err(e) = self
                .sock
                .send_to(self.notify(&nt, &usn, alive).as_bytes(), dest)
                .await
            {
                warn!("SSDP notify failed: {e}");
            }
        }
    }

    pub async fn byebye(&self) {
        self.announce(false).await;
    }

    pub async fn run(self: Arc<Self>) {
        let me = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(ANNOUNCE_EVERY);
            loop {
                tick.tick().await;
                me.announce(true).await;
            }
        });

        let mut buf = [0u8; 4096];
        loop {
            let (n, peer) = match self.sock.recv_from(&mut buf).await {
                Ok(r) => r,
                Err(e) => {
                    warn!("SSDP receive error: {e}");
                    continue;
                }
            };
            let msg = String::from_utf8_lossy(&buf[..n]);
            if let Some(st) = parse_msearch(&msg) {
                self.respond(&st, peer).await;
            }
        }
    }

    async fn respond(&self, st: &str, peer: SocketAddr) {
        let matches: Vec<_> = self
            .targets()
            .into_iter()
            .filter(|(nt, _)| st == "ssdp:all" || st == nt)
            .collect();
        if matches.is_empty() {
            return;
        }
        info!("SSDP M-SEARCH from {peer} for {st}");
        let date = httpdate::fmt_http_date(std::time::SystemTime::now());
        for (nt, usn) in matches {
            let resp = format!(
                "HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age={MAX_AGE}\r\nDATE: {date}\r\nEXT:\r\nLOCATION: {}\r\nSERVER: {}\r\nST: {nt}\r\nUSN: {usn}\r\nContent-Length: 0\r\n\r\n",
                self.location, self.server
            );
            if let Err(e) = self.sock.send_to(resp.as_bytes(), peer).await {
                debug!("SSDP reply to {peer} failed: {e}");
            }
        }
    }
}

/// Returns the ST of a valid M-SEARCH request.
fn parse_msearch(msg: &str) -> Option<String> {
    let mut lines = msg.lines();
    if !lines
        .next()?
        .trim()
        .to_ascii_uppercase()
        .starts_with("M-SEARCH")
    {
        return None;
    }
    let mut st = None;
    let mut discover = false;
    for line in lines {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let v = v.trim();
        match k.trim().to_ascii_uppercase().as_str() {
            "ST" => st = Some(v.to_string()),
            "MAN" => discover = v.trim_matches('"') == "ssdp:discover",
            _ => {}
        }
    }
    discover.then_some(st?)
}

#[cfg(test)]
mod tests {
    use super::parse_msearch;

    #[test]
    fn msearch() {
        let m = "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\nST: urn:schemas-upnp-org:device:MediaServer:1\r\n\r\n";
        assert_eq!(
            parse_msearch(m).as_deref(),
            Some("urn:schemas-upnp-org:device:MediaServer:1")
        );
        assert_eq!(parse_msearch("NOTIFY * HTTP/1.1\r\nST: x\r\n"), None);
    }
}
