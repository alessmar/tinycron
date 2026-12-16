// SPDX-License-Identifier: GPL-2.0-or-later
// smtp_send for script plugins: one message (plain text and/or HTML) over SMTP with STARTTLS required, and login.

use lettre::message::header::ContentType;
use lettre::message::{Mailbox, MultiPart, SinglePart};
use lettre::transport::smtp::authentication::Credentials;
use lettre::{Message, SmtpTransport, Transport};
use std::time::Duration;

/// What a script passes to smtp_send.
pub struct Mail {
    pub host: String,
    pub port: u16,
    pub user: Option<String>, // defaults to the address in `from`
    pub password: String,
    pub from: String,
    pub to: Vec<String>, // each "a@x.org" or "Name <a@x.org>"; one entry may also be a comma separated list
    pub subject: String,
    pub text: Option<String>,
    pub html: Option<String>,
}

/// The addresses of a list such as "x@a.org, Ana <ana@b.org>": empty entries are skipped.
fn mailboxes(entries: &[String]) -> Result<Vec<Mailbox>, String> {
    let all: Vec<&str> = entries.iter().flat_map(|e| e.split(',')).map(str::trim).filter(|e| !e.is_empty()).collect();
    if all.is_empty() {
        return Err("no recipient".into());
    }
    all.iter().map(|a| a.parse::<Mailbox>().map_err(|e| format!("bad address '{a}': {e}"))).collect()
}

/// The message, without sending it. Headers are encoded as needed (a non-ASCII subject becomes RFC 2047 words).
pub fn build(m: &Mail) -> Result<Message, String> {
    let from: Mailbox = m.from.parse().map_err(|e| format!("bad from address '{}': {e}", m.from))?;
    let mut b = Message::builder().from(from).subject(&m.subject);
    for to in mailboxes(&m.to)? {
        b = b.to(to);
    }
    let text = |t: &String| SinglePart::builder().header(ContentType::TEXT_PLAIN).body(t.clone());
    let html = |h: &String| SinglePart::builder().header(ContentType::TEXT_HTML).body(h.clone());
    let msg = match (&m.text, &m.html) {
        (Some(t), Some(h)) => b.multipart(MultiPart::alternative().singlepart(text(t)).singlepart(html(h))),
        (Some(t), None) => b.singlepart(text(t)),
        (None, Some(h)) => b.singlepart(html(h)),
        (None, None) => return Err("the message needs text or html".into()),
    };
    msg.map_err(|e| e.to_string())
}

/// Builds and sends. Returns how many recipients the server accepted the message for.
pub fn send(m: &Mail, timeout: Duration) -> Result<usize, String> {
    let msg = build(m)?;
    let user = match &m.user {
        Some(u) => u.clone(),
        None => m.from.parse::<Mailbox>().map(|b| b.email.to_string()).map_err(|e| e.to_string())?,
    };
    let transport = SmtpTransport::starttls_relay(&m.host) // fails if the server does not offer STARTTLS
        .map_err(|e| format!("SMTP {}: {e}", m.host))?
        .port(m.port)
        .credentials(Credentials::new(user, m.password.clone()))
        .timeout(Some(timeout))
        .build();
    transport.send(&msg).map_err(|e| format!("SMTP {}:{}: {e}", m.host, m.port))?;
    Ok(msg.envelope().to().len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mail(to: &[&str]) -> Mail {
        Mail {
            host: "smtp.example".into(),
            port: 587,
            user: None,
            password: "p".into(),
            from: "Ana <ana@mail.example>".into(),
            to: to.iter().map(|s| s.to_string()).collect(),
            subject: "Caffè € con workshop di ceramica e vetro soffiato a Biella".into(),
            text: Some("testo".into()),
            html: Some("<p>html</p>".into()),
        }
    }

    #[test]
    fn message_and_addresses() {
        let m = build(&mail(&["x@a.org, Ana <ana@b.org> ,, \" c\" <c@d.org>,"])).unwrap();
        let to: Vec<String> = m.envelope().to().iter().map(|a| a.to_string()).collect();
        assert_eq!(to, ["x@a.org", "ana@b.org", "c@d.org"]);
        let raw = String::from_utf8(m.formatted()).unwrap();
        assert!(raw.contains("From: Ana <ana@mail.example>\r\n"), "{raw}");
        assert!(raw.contains("Subject: =?utf-8?b?") || raw.contains("Subject: =?UTF-8?B?"), "{raw}"); // non-ASCII subject is encoded
        assert!(raw.contains("multipart/alternative") && raw.contains("text/html"));
        assert!(raw.bytes().zip(raw.bytes().skip(1)).all(|(a, b)| b != b'\n' || a == b'\r')); // CRLF line ends
        assert!(build(&mail(&[" , "])).is_err());
        assert!(build(&mail(&["not an address"])).is_err());
    }
}
