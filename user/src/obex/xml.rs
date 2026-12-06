//! Just enough XML for PBAP and MAP listings: the attributes of every
//! element with a given name (`<card handle=".." name=".."/>`,
//! `<msg ...>`, `<folder name=".."/>`, `<event ...>`). These objects are
//! flat; their contents and nesting are not needed.

use std::collections::HashMap;

/// The attributes of each `<tag ...>` element, in document order.
pub fn elements(doc: &str, tag: &str) -> Vec<HashMap<String, String>> {
    let mut out = Vec::new();
    let open = format!("<{tag}");
    let mut rest = doc;
    while let Some(i) = rest.find(&open) {
        let after = &rest[i + open.len()..];
        // `<cardx` is another element.
        if !after.starts_with(|c: char| c.is_whitespace() || c == '/' || c == '>') {
            rest = after;
            continue;
        }
        let end = after.find('>').unwrap_or(after.len());
        out.push(attributes(&after[..end]));
        rest = &after[end..];
    }
    out
}

fn attributes(mut s: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    loop {
        s = s.trim_start_matches(|c: char| c.is_whitespace() || c == '/');
        let Some(eq) = s.find('=') else { break };
        let key = s[..eq].trim().to_string();
        let v = s[eq + 1..].trim_start();
        let Some(q) = v.chars().next().filter(|c| *c == '"' || *c == '\'') else { break };
        let v = &v[1..];
        let Some(close) = v.find(q) else { break };
        out.insert(key, unescape(&v[..close]));
        s = &v[close + 1..];
    }
    out
}

pub fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        let Some(semi) = tail.find(';') else {
            out.push_str(tail);
            return out;
        };
        let ent = &tail[1..semi];
        let ch = match ent {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ if ent.starts_with("#x") => u32::from_str_radix(&ent[2..], 16).ok().and_then(char::from_u32),
            _ if ent.starts_with('#') => ent[1..].parse().ok().and_then(char::from_u32),
            _ => None,
        };
        match ch {
            Some(c) => out.push(c),
            None => out.push_str(&tail[..=semi]),
        }
        rest = &tail[semi + 1..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vcard_listing() {
        let doc = r#"<?xml version="1.0"?>
<!DOCTYPE vcard-listing SYSTEM "vcard-listing.dtd">
<vCard-listing version="1.0">
  <card handle="0.vcf" name="Owner"/>
  <card handle = '1.vcf' name="M&#252;ller;Anna &amp; Co"/>
</vCard-listing>"#;
        let cards = elements(doc, "card");
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[0]["handle"], "0.vcf");
        assert_eq!(cards[1]["handle"], "1.vcf");
        assert_eq!(cards[1]["name"], "Müller;Anna & Co");
        assert!(elements(doc, "car").is_empty());
    }

    #[test]
    fn event_report() {
        let doc = r#"<MAP-event-report version="1.0"><event type="NewMessage" handle="20000100001" folder="TELECOM/MSG/INBOX" msg_type="SMS_GSM" /></MAP-event-report>"#;
        let ev = elements(doc, "event");
        assert_eq!(ev[0]["type"], "NewMessage");
        assert_eq!(ev[0]["folder"], "TELECOM/MSG/INBOX");
    }
}
