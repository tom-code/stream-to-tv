//! UPnP control point side: finds MediaRenderers (TVs) on the LAN and drives
//! their AVTransport service, so we can push a video to a TV.

use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;
use tracing::{debug, warn};

use crate::didl;
use crate::httpc::{self, Url};
use crate::soap;
use crate::xml::{first_text, sections};

const RENDERER: &str = "urn:schemas-upnp-org:device:MediaRenderer:1";
const TIMEOUT: Duration = Duration::from_secs(5);
/// SetAVTransportURI can block while the TV shows its "allow this device?" prompt.
const LOAD_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct Renderer {
    /// The device's UDN; stays the same when its address changes.
    pub id: String,
    pub name: String,
    pub model: String,
    /// AVTransport control URL.
    pub avt: Url,
    /// The AVTransport service type the device declared (version may be > 1).
    avt_type: String,
}

impl Renderer {
    /// Builds a renderer from its device description, if it has AVTransport.
    pub fn from_description(location: &Url, doc: &str) -> Option<Renderer> {
        let base = first_text(doc, "URLBase")
            .and_then(|b| Url::parse(&b).ok())
            .unwrap_or_else(|| location.clone());
        let (avt_type, control) = sections(doc, "service").into_iter().find_map(|svc| {
            let ty = first_text(svc, "serviceType")?;
            ty.contains(":service:AVTransport:")
                .then(|| Some((ty, first_text(svc, "controlURL")?)))?
        })?;
        Some(Renderer {
            id: first_text(doc, "UDN").unwrap_or_else(|| location.to_string()),
            name: first_text(doc, "friendlyName").unwrap_or_else(|| location.host.clone()),
            model: first_text(doc, "modelName").unwrap_or_default(),
            avt: base.join(&control).ok()?,
            avt_type,
        })
    }

    async fn call(
        &self,
        action: &str,
        args: &[(&str, String)],
        timeout: Duration,
    ) -> Result<HashMap<String, String>> {
        let mut all = vec![("InstanceID", "0".to_string())];
        all.extend(args.iter().cloned());
        soap::call(&self.avt, &self.avt_type, action, &all, timeout).await
    }

    pub async fn set_uri(&self, uri: &str, metadata: &str) -> Result<()> {
        self.call(
            "SetAVTransportURI",
            &[
                ("CurrentURI", uri.to_string()),
                ("CurrentURIMetaData", metadata.to_string()),
            ],
            LOAD_TIMEOUT,
        )
        .await
        .map(drop)
    }

    pub async fn play(&self) -> Result<()> {
        self.call("Play", &[("Speed", "1".into())], TIMEOUT)
            .await
            .map(drop)
    }

    pub async fn pause(&self) -> Result<()> {
        self.call("Pause", &[], TIMEOUT).await.map(drop)
    }

    pub async fn stop(&self) -> Result<()> {
        self.call("Stop", &[], TIMEOUT).await.map(drop)
    }

    /// Seeks to an absolute position in seconds.
    pub async fn seek(&self, secs: f64) -> Result<()> {
        self.call(
            "Seek",
            &[("Unit", "REL_TIME".into()), ("Target", didl::fmt_hms(secs))],
            TIMEOUT,
        )
        .await
        .map(drop)
    }

    /// Stops whatever is playing, loads `uri` and starts playback.
    pub async fn load_and_play(&self, uri: &str, metadata: &str) -> Result<()> {
        if let Err(e) = self.stop().await {
            debug!("stop before load: {e:#}");
        }
        self.set_uri(uri, metadata).await?;
        self.play().await
    }

    /// `CurrentTransportState`: PLAYING, PAUSED_PLAYBACK, STOPPED, TRANSITIONING,
    /// NO_MEDIA_PRESENT.
    pub async fn transport_state(&self) -> Result<String> {
        let r = self.call("GetTransportInfo", &[], TIMEOUT).await?;
        Ok(r.get("CurrentTransportState").cloned().unwrap_or_default())
    }

    /// (position, duration) in seconds, each if the TV reports it.
    pub async fn position(&self) -> Result<(Option<f64>, Option<f64>)> {
        let r = self.call("GetPositionInfo", &[], TIMEOUT).await?;
        let t = |k: &str| r.get(k).and_then(|v| didl::parse_time(v));
        Ok((t("RelTime"), t("TrackDuration").filter(|&d| d > 0.0)))
    }
}

/// Builds the M-SEARCH request for renderers.
fn msearch() -> String {
    format!(
        "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\nST: {RENDERER}\r\nUSER-AGENT: {}/1.0 UPnP/1.0 stream/{}\r\n\r\n",
        std::env::consts::OS,
        env!("CARGO_PKG_VERSION")
    )
}

/// (LOCATION, device uuid) from an M-SEARCH reply.
fn parse_reply(msg: &str) -> Option<(String, String)> {
    let mut lines = msg.lines();
    if !lines
        .next()?
        .to_ascii_uppercase()
        .starts_with("HTTP/1.1 200")
    {
        return None;
    }
    let (mut location, mut usn) = (None, None);
    for line in lines {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        match k.trim().to_ascii_uppercase().as_str() {
            "LOCATION" => location = Some(v.trim().to_string()),
            "USN" => usn = Some(v.trim().to_string()),
            _ => {}
        }
    }
    let location = location?;
    let uuid = usn
        .as_deref()
        .map(|u| u.split("::").next().unwrap_or(u).to_string())
        .unwrap_or_else(|| location.clone());
    Some((location, uuid))
}

/// Searches the LAN for renderers with AVTransport for `wait`.
pub async fn discover(ip: Ipv4Addr, wait: Duration) -> Result<Vec<Renderer>> {
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    // An ephemeral port, so a server already on port 1900 is not disturbed.
    s.bind(&SocketAddrV4::new(ip, 0).into())
        .context("binding UDP socket for discovery")?;
    s.set_multicast_if_v4(&ip)?;
    s.set_multicast_ttl_v4(4)?;
    s.set_nonblocking(true)?;
    let sock = UdpSocket::from_std(s.into())?;
    let dest = SocketAddr::from((Ipv4Addr::new(239, 255, 255, 250), 1900));
    let req = msearch();

    let mut seen = HashSet::new();
    let mut locations = Vec::new();
    let deadline = tokio::time::Instant::now() + wait;
    let mut resend = tokio::time::interval(Duration::from_millis(700));
    let mut sent = 0;
    let mut buf = [0u8; 4096];
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => break,
            _ = resend.tick(), if sent < 3 => {
                sent += 1;
                if let Err(e) = sock.send_to(req.as_bytes(), dest).await {
                    warn!("sending M-SEARCH: {e}");
                }
            }
            r = sock.recv_from(&mut buf) => {
                let Ok((n, peer)) = r else { continue };
                if let Some((loc, uuid)) = parse_reply(&String::from_utf8_lossy(&buf[..n]))
                    && seen.insert(uuid)
                {
                    debug!("renderer at {peer}: {loc}");
                    locations.push(loc);
                }
            }
        }
    }

    let fetches = locations.into_iter().map(|loc| async move {
        let url = Url::parse(&loc).ok()?;
        match httpc::request("GET", &url, &[], "", Duration::from_secs(3)).await {
            Ok((200, doc)) => Renderer::from_description(&url, &doc),
            Ok((status, _)) => {
                debug!("{url}: HTTP {status}");
                None
            }
            Err(e) => {
                debug!("{e:#}");
                None
            }
        }
    });
    let mut found: Vec<Renderer> = futures_util::future::join_all(fetches)
        .await
        .into_iter()
        .flatten()
        .collect();
    found.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(found)
}

/// Picks the TV whose name contains `tv` (case-insensitive), or the only one.
pub fn pick(list: Vec<Renderer>, tv: Option<&str>) -> Result<Renderer> {
    let names = |l: &[Renderer]| {
        l.iter()
            .map(|r| format!("\"{}\"", r.name))
            .collect::<Vec<_>>()
            .join(", ")
    };
    if list.is_empty() {
        bail!("no TV found; is it switched on and on the same network?");
    }
    let matches: Vec<Renderer> = match tv {
        Some(t) => {
            let t = t.to_lowercase();
            list.iter()
                .filter(|r| r.name.to_lowercase().contains(&t))
                .cloned()
                .collect()
        }
        None => list.clone(),
    };
    match (matches.len(), tv) {
        (1, _) => Ok(matches.into_iter().next().unwrap()),
        (0, Some(t)) => bail!("no TV matches \"{t}\"; found {}", names(&list)),
        (_, Some(t)) => bail!("several TVs match \"{t}\": {}", names(&matches)),
        (_, None) => bail!("several TVs found, choose one with --tv: {}", names(&list)),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use axum::Router;
    use axum::http::HeaderMap;
    use axum::response::Response;
    use axum::routing::{get, post};

    const DESC: &str = r#"<?xml version="1.0"?>
<root xmlns="urn:schemas-upnp-org:device-1-0" xmlns:sec="http://www.sec.co.kr/dlna">
<specVersion><major>1</major><minor>0</minor></specVersion>
<device><deviceType>urn:schemas-upnp-org:device:MediaRenderer:1</deviceType>
<friendlyName>[TV] Samsung Q80 &amp; co</friendlyName><modelName>QE55Q80</modelName>
<UDN>uuid:0ad4f2b6-1234</UDN>
<serviceList>
<service><serviceType>urn:schemas-upnp-org:service:RenderingControl:1</serviceType><controlURL>/upnp/control/RenderingControl1</controlURL></service>
<service><serviceType>urn:schemas-upnp-org:service:ConnectionManager:1</serviceType><controlURL>/upnp/control/ConnectionManager1</controlURL></service>
<service><serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType><controlURL>/upnp/control/AVTransport1</controlURL></service>
</serviceList></device></root>"#;

    fn r(name: &str) -> Renderer {
        Renderer {
            id: name.into(),
            name: name.into(),
            model: String::new(),
            avt: Url::parse("http://h/").unwrap(),
            avt_type: "urn:schemas-upnp-org:service:AVTransport:1".into(),
        }
    }

    #[test]
    fn description() {
        let loc = Url::parse("http://192.168.1.50:9197/dmr").unwrap();
        let tv = Renderer::from_description(&loc, DESC).unwrap();
        assert_eq!(tv.name, "[TV] Samsung Q80 & co");
        assert_eq!(tv.id, "uuid:0ad4f2b6-1234");
        assert_eq!(tv.model, "QE55Q80");
        assert_eq!(
            tv.avt.to_string(),
            "http://192.168.1.50:9197/upnp/control/AVTransport1"
        );
        let no_avt = DESC.replace("AVTransport", "Other");
        assert!(Renderer::from_description(&loc, &no_avt).is_none());
    }

    #[test]
    fn msearch_reply() {
        let m = "HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=1800\r\nLOCATION: http://192.168.1.50:9197/dmr\r\nST: urn:schemas-upnp-org:device:MediaRenderer:1\r\nUSN: uuid:abc::urn:schemas-upnp-org:device:MediaRenderer:1\r\n\r\n";
        assert_eq!(
            parse_reply(m),
            Some(("http://192.168.1.50:9197/dmr".into(), "uuid:abc".into()))
        );
        assert_eq!(parse_reply("NOTIFY * HTTP/1.1\r\nLOCATION: x\r\n"), None);
        assert!(msearch().contains("ST: urn:schemas-upnp-org:device:MediaRenderer:1\r\n"));
    }

    #[test]
    fn picking() {
        let list = || vec![r("[TV] Living Room"), r("[TV] Bedroom")];
        assert_eq!(
            pick(list(), Some("living")).unwrap().name,
            "[TV] Living Room"
        );
        assert!(pick(list(), None).unwrap_err().to_string().contains("--tv"));
        assert!(pick(list(), Some("kitchen")).is_err());
        assert!(
            pick(list(), Some("[tv]"))
                .unwrap_err()
                .to_string()
                .contains("several")
        );
        assert_eq!(pick(vec![r("Only")], None).unwrap().name, "Only");
        assert!(pick(vec![], None).is_err());
    }

    pub(crate) type Log = Arc<Mutex<Vec<(String, HashMap<String, String>)>>>;

    /// A fake TV: serves DESC and records AVTransport actions.
    pub(crate) async fn fake_tv() -> (Url, Log) {
        let log: Log = Arc::default();
        let l = log.clone();
        let app = Router::new().route("/dmr", get(|| async { DESC })).route(
            "/upnp/control/AVTransport1",
            post(move |headers: HeaderMap, body: String| async move {
                let (svc, act) = soap::action(&headers).unwrap();
                let args = crate::xml::action_args(&body, &act);
                l.lock().unwrap().push((act.clone(), args));
                let out: Vec<(&str, String)> = match act.as_str() {
                    "GetPositionInfo" => vec![
                        ("RelTime", "0:10:00".into()),
                        ("TrackDuration", "1:40:00".into()),
                    ],
                    "GetTransportInfo" => vec![("CurrentTransportState", "PLAYING".into())],
                    _ => vec![],
                };
                let resp: Response = soap::ok(&svc, &act, &out);
                resp
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await });
        (
            Url::parse(&format!("http://127.0.0.1:{port}/dmr")).unwrap(),
            log,
        )
    }

    #[tokio::test]
    async fn drives_fake_tv() {
        let (loc, log) = fake_tv().await;
        let (status, doc) = httpc::request("GET", &loc, &[], "", TIMEOUT).await.unwrap();
        assert_eq!(status, 200);
        let tv = Renderer::from_description(&loc, &doc).unwrap();

        let meta = r#"<DIDL-Lite><item id="a"><dc:title>A &amp; B</dc:title></item></DIDL-Lite>"#;
        tv.load_and_play("http://10.0.0.1:8200/media/a.ts", meta)
            .await
            .unwrap();
        tv.seek(3725.4).await.unwrap();
        assert_eq!(tv.transport_state().await.unwrap(), "PLAYING");
        assert_eq!(tv.position().await.unwrap(), (Some(600.0), Some(6000.0)));

        let log = log.lock().unwrap();
        let acts: Vec<&str> = log.iter().map(|(a, _)| a.as_str()).collect();
        assert_eq!(
            acts,
            [
                "Stop",
                "SetAVTransportURI",
                "Play",
                "Seek",
                "GetTransportInfo",
                "GetPositionInfo"
            ]
        );
        let set = &log[1].1;
        assert_eq!(set["InstanceID"], "0");
        assert_eq!(set["CurrentURI"], "http://10.0.0.1:8200/media/a.ts");
        assert_eq!(
            set["CurrentURIMetaData"], meta,
            "metadata survives escaping"
        );
        assert_eq!(log[2].1["Speed"], "1");
        assert_eq!(log[3].1["Unit"], "REL_TIME");
        assert_eq!(log[3].1["Target"], "1:02:05");
    }
}
