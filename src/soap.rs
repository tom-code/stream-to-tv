//! SOAP envelopes for UPnP control requests.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Result, bail};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};

use crate::httpc::{self, Url};
use crate::xml::{action_args, escape};

/// Parses `SOAPACTION: "urn:...:service:ContentDirectory:1#Browse"` into
/// (service type, action name).
pub fn action(headers: &HeaderMap) -> Option<(String, String)> {
    let v = headers
        .get("soapaction")?
        .to_str()
        .ok()?
        .trim()
        .trim_matches('"');
    let (svc, act) = v.split_once('#')?;
    Some((svc.to_string(), act.to_string()))
}

fn xml_response(status: StatusCode, body: String) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, r#"text/xml; charset="utf-8""#)],
        body,
    )
        .into_response()
}

fn envelope(inner: String) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body>{inner}</s:Body></s:Envelope>"#
    )
}

/// The body of a control request. `args` values are escaped here.
pub fn request_body(service: &str, action: &str, args: &[(&str, String)]) -> String {
    let mut inner = format!(r#"<u:{action} xmlns:u="{service}">"#);
    for (k, v) in args {
        inner.push_str(&format!("<{k}>{}</{k}>", escape(v)));
    }
    inner.push_str(&format!("</u:{action}>"));
    envelope(inner)
}

/// A failed control request, with the UPnP error code when the device sent one.
#[derive(Debug)]
pub struct UpnpError {
    pub action: String,
    pub code: Option<u16>,
    pub desc: String,
}

impl std::fmt::Display for UpnpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.code {
            Some(c) => write!(f, "{} failed: UPnP {c}: {}", self.action, self.desc),
            None => write!(f, "{} failed: {}", self.action, self.desc),
        }
    }
}

impl std::error::Error for UpnpError {}

/// Interprets a control response: the action's out-arguments, or an error.
pub fn parse_reply(action: &str, status: u16, body: &str) -> Result<HashMap<String, String>> {
    if status == 200 {
        return Ok(action_args(body, &format!("{action}Response")));
    }
    let detail = action_args(body, "UPnPError");
    let code = detail.get("errorCode").and_then(|c| c.trim().parse().ok());
    let desc = detail
        .get("errorDescription")
        .map(|d| d.trim().to_string())
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| format!("HTTP {status}"));
    bail!(UpnpError {
        action: action.to_string(),
        code,
        desc
    })
}

/// Invokes `action` on a device's control URL and returns its out-arguments.
pub async fn call(
    url: &Url,
    service: &str,
    action: &str,
    args: &[(&str, String)],
    timeout: Duration,
) -> Result<HashMap<String, String>> {
    let body = request_body(service, action, args);
    let soapaction = format!("\"{service}#{action}\"");
    let (status, reply) = httpc::request(
        "POST",
        url,
        &[
            ("Content-Type", r#"text/xml; charset="utf-8""#),
            ("SOAPACTION", &soapaction),
        ],
        &body,
        timeout,
    )
    .await?;
    parse_reply(action, status, &reply)
}

/// Successful action response. `args` values are escaped here.
pub fn ok(service: &str, action: &str, args: &[(&str, String)]) -> Response {
    let mut body = format!(
        r#"<?xml version="1.0" encoding="utf-8"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body><u:{action}Response xmlns:u="{service}">"#
    );
    for (k, v) in args {
        body.push_str(&format!("<{k}>{}</{k}>", escape(v)));
    }
    body.push_str(&format!("</u:{action}Response></s:Body></s:Envelope>"));
    xml_response(StatusCode::OK, body)
}

/// UPnP error, e.g. 401 Invalid Action, 402 Invalid Args, 701 No such object.
pub fn fault(code: u16, desc: &str) -> Response {
    let body = format!(
        r#"<?xml version="1.0" encoding="utf-8"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body><s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail><UPnPError xmlns="urn:schemas-upnp-org:control-1-0"><errorCode>{code}</errorCode><errorDescription>{}</errorDescription></UPnPError></detail></s:Fault></s:Body></s:Envelope>"#,
        escape(desc)
    );
    xml_response(StatusCode::INTERNAL_SERVER_ERROR, body)
}

#[cfg(test)]
mod tests {
    use super::*;

    const AVT: &str = "urn:schemas-upnp-org:service:AVTransport:1";

    #[test]
    fn builds_request() {
        let b = request_body(
            AVT,
            "Seek",
            &[("InstanceID", "0".into()), ("Target", "a<b".into())],
        );
        assert!(b.contains(r#"<u:Seek xmlns:u="urn:schemas-upnp-org:service:AVTransport:1">"#));
        assert!(b.contains("<InstanceID>0</InstanceID><Target>a&lt;b</Target></u:Seek>"));
        assert_eq!(action_args(&b, "Seek")["Target"], "a<b");
    }

    #[test]
    fn parses_replies() {
        let ok = r#"<s:Envelope><s:Body><u:GetTransportInfoResponse xmlns:u="x"><CurrentTransportState>PLAYING</CurrentTransportState></u:GetTransportInfoResponse></s:Body></s:Envelope>"#;
        assert_eq!(
            parse_reply("GetTransportInfo", 200, ok).unwrap()["CurrentTransportState"],
            "PLAYING"
        );

        let fault = r#"<s:Envelope><s:Body><s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail><UPnPError xmlns="urn:schemas-upnp-org:control-1-0"><errorCode>716</errorCode><errorDescription>Resource not found</errorDescription></UPnPError></detail></s:Fault></s:Body></s:Envelope>"#;
        let e = parse_reply("SetAVTransportURI", 500, fault).unwrap_err();
        let u = e.downcast_ref::<UpnpError>().unwrap();
        assert_eq!(u.code, Some(716));
        assert_eq!(
            e.to_string(),
            "SetAVTransportURI failed: UPnP 716: Resource not found"
        );

        let e = parse_reply("Play", 503, "").unwrap_err();
        assert_eq!(e.to_string(), "Play failed: HTTP 503");
    }
}
