//! Minimal XML helpers: escaping and a tiny tokenizer that is just enough
//! to read UPnP SOAP action arguments.

use std::collections::HashMap;

/// Escape text for use in XML element content or attribute values.
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            // Control characters are not allowed in XML 1.0.
            c if (c as u32) < 0x20 && !matches!(c, '\t' | '\n' | '\r') => {}
            c => out.push(c),
        }
    }
    out
}

pub fn unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(end) = rest.find(';') else { break };
        let ent = &rest[1..end];
        let decoded = match ent {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                u32::from_str_radix(&ent[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
            }
            _ if ent.starts_with('#') => ent[1..].parse().ok().and_then(char::from_u32),
            _ => None,
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[derive(Debug, PartialEq)]
enum Token<'a> {
    Start(&'a str),
    End(&'a str),
    Empty(&'a str),
    Text(String),
}

fn local(name: &str) -> &str {
    name.rsplit(':').next().unwrap_or(name)
}

fn tokenize(doc: &str) -> Vec<Token<'_>> {
    let mut tokens = Vec::new();
    let mut rest = doc;
    while !rest.is_empty() {
        if let Some(stripped) = rest.strip_prefix("<![CDATA[") {
            let end = stripped.find("]]>").unwrap_or(stripped.len());
            tokens.push(Token::Text(stripped[..end].to_string()));
            rest = stripped.get(end + 3..).unwrap_or("");
        } else if let Some(stripped) = rest.strip_prefix("<!--") {
            let end = stripped
                .find("-->")
                .map(|e| e + 3)
                .unwrap_or(stripped.len());
            rest = &stripped[end..];
        } else if rest.starts_with('<') {
            let end = rest.find('>').unwrap_or(rest.len());
            let inner = &rest[1..end];
            rest = rest.get(end + 1..).unwrap_or("");
            if inner.starts_with('?') || inner.starts_with('!') {
                continue;
            }
            if let Some(name) = inner.strip_prefix('/') {
                tokens.push(Token::End(local(name.trim())));
            } else {
                let empty = inner.ends_with('/');
                let inner = inner.trim_end_matches('/');
                let name = local(inner.split_whitespace().next().unwrap_or(""));
                tokens.push(if empty {
                    Token::Empty(name)
                } else {
                    Token::Start(name)
                });
            }
        } else {
            let end = rest.find('<').unwrap_or(rest.len());
            tokens.push(Token::Text(unescape(&rest[..end])));
            rest = &rest[end..];
        }
    }
    tokens
}

/// Returns the direct child elements of the first `<action>` element (any
/// namespace prefix) as name -> text content.
pub fn action_args(doc: &str, action: &str) -> HashMap<String, String> {
    let mut args = HashMap::new();
    let tokens = tokenize(doc);
    let Some(start) = tokens.iter().position(|t| *t == Token::Start(action)) else {
        return args;
    };
    let mut depth = 0usize;
    let mut current: Option<(&str, String)> = None;
    for tok in &tokens[start + 1..] {
        match tok {
            Token::Start(name) => {
                depth += 1;
                if depth == 1 {
                    current = Some((name, String::new()));
                }
            }
            Token::Empty(name) if depth == 0 => {
                args.insert(name.to_string(), String::new());
            }
            Token::Empty(_) => {}
            Token::Text(t) => {
                if let Some((_, buf)) = current.as_mut()
                    && depth == 1
                {
                    buf.push_str(t);
                }
            }
            Token::End(_) => {
                if depth == 0 {
                    break;
                }
                if depth == 1
                    && let Some((name, buf)) = current.take()
                {
                    args.insert(name.to_string(), buf);
                }
                depth -= 1;
            }
        }
    }
    args
}

/// Start tags `<tag ...>` (any namespace prefix) in `doc`: (start of the
/// tag, end just past its `>`, self-closing).
fn open_tags<'a>(doc: &'a str, tag: &'a str) -> impl Iterator<Item = (usize, usize, bool)> + 'a {
    doc.match_indices('<').filter_map(move |(i, _)| {
        let rest = &doc[i + 1..];
        let end = rest.find('>')?;
        let inner = &rest[..end];
        let name = inner
            .split(|c: char| c.is_whitespace() || c == '/')
            .next()?;
        (!name.is_empty() && !inner.starts_with(['/', '?', '!']) && local(name) == tag).then_some((
            i,
            i + 1 + end + 1,
            inner.ends_with('/'),
        ))
    })
}

/// End of the element whose content starts at `from`: the position of its
/// matching `</tag>` and the position just past it.
fn close_tag(doc: &str, tag: &str, from: usize) -> Option<(usize, usize)> {
    let mut depth = 0usize;
    let mut pos = from;
    while let Some(off) = doc[pos..].find('<') {
        let i = pos + off;
        let rest = &doc[i + 1..];
        let end = rest.find('>')?;
        let inner = &rest[..end];
        if let Some(name) = inner.strip_prefix('/') {
            if local(name.trim()) == tag {
                if depth == 0 {
                    return Some((i, i + 1 + end + 1));
                }
                depth -= 1;
            }
        } else if !inner.ends_with('/')
            && local(inner.split_whitespace().next().unwrap_or("")) == tag
        {
            depth += 1;
        }
        pos = i + 1;
    }
    None
}

/// Raw inner markup of every outermost `<tag>` element (any namespace
/// prefix), in document order. Self-closing elements give "".
pub fn sections<'a>(doc: &'a str, tag: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut skip_to = 0;
    for (start, content, empty) in open_tags(doc, tag) {
        if start < skip_to {
            continue;
        }
        if empty {
            out.push("");
            skip_to = content;
        } else if let Some((close, after)) = close_tag(doc, tag, content) {
            out.push(&doc[content..close]);
            skip_to = after;
        }
    }
    out
}

/// Unescaped, trimmed text of the first `<tag>` element.
pub fn first_text(doc: &str, tag: &str) -> Option<String> {
    let raw = sections(doc, tag).into_iter().next()?;
    let raw = raw.trim();
    let raw = raw
        .strip_prefix("<![CDATA[")
        .and_then(|r| r.strip_suffix("]]>"))
        .map(str::to_string)
        .unwrap_or_else(|| unescape(raw));
    Some(raw.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_roundtrip() {
        let s = "Tom & Jerry <\"1\"> 'x'";
        assert_eq!(unescape(&escape(s)), s);
        assert_eq!(escape("a&b"), "a&amp;b");
    }

    #[test]
    fn sections_and_text() {
        let doc = r#"<?xml version="1.0"?><root xmlns="urn:schemas-upnp-org:device-1-0">
<device><friendlyName>[TV] Living &amp; Room</friendlyName>
<serviceList>
<service><serviceType>urn:schemas-upnp-org:service:RenderingControl:1</serviceType><controlURL>/rc</controlURL></service>
<service><serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType><controlURL>upnp/control/AVTransport1</controlURL></service>
</serviceList><x:empty/><deviceList><device><friendlyName>inner</friendlyName></device></deviceList></device></root>"#;
        assert_eq!(
            first_text(doc, "friendlyName").as_deref(),
            Some("[TV] Living & Room")
        );
        let svcs = sections(doc, "service");
        assert_eq!(svcs.len(), 2);
        assert_eq!(
            first_text(svcs[1], "controlURL").as_deref(),
            Some("upnp/control/AVTransport1")
        );
        assert_eq!(
            sections(doc, "device").len(),
            1,
            "nested devices stay inside the outer one"
        );
        assert_eq!(sections(doc, "empty"), [""]);
        assert!(sections(doc, "serviceType").len() == 2);
        assert_eq!(first_text(doc, "missing"), None);
    }

    #[test]
    fn parses_browse() {
        let doc = r#"<?xml version="1.0"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body>
<u:Browse xmlns:u="urn:schemas-upnp-org:service:ContentDirectory:1">
<ObjectID>abc</ObjectID><BrowseFlag>BrowseDirectChildren</BrowseFlag>
<Filter>dc:title,res@size</Filter><StartingIndex>0</StartingIndex>
<RequestedCount>25</RequestedCount><SortCriteria/>
<Weird><![CDATA[a<b]]></Weird><Amp>x&amp;y</Amp>
</u:Browse></s:Body></s:Envelope>"#;
        let a = action_args(doc, "Browse");
        assert_eq!(a["ObjectID"], "abc");
        assert_eq!(a["BrowseFlag"], "BrowseDirectChildren");
        assert_eq!(a["RequestedCount"], "25");
        assert_eq!(a["SortCriteria"], "");
        assert_eq!(a["Weird"], "a<b");
        assert_eq!(a["Amp"], "x&y");
    }
}
