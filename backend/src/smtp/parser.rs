use chrono::{DateTime, Utc};
use mail_parser::{MessageParser, PartKind, PartRole};
use tracing::warn;
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmailAttachment {
    pub filename: Option<String>,
    pub content_type: Option<String>,
    pub data: Vec<u8>,
    pub content_id: Option<String>,
    pub disposition: Option<String>,
}

/// A message as received over SMTP, before MIME parsing.
#[derive(Debug, Clone)]
pub struct RawEmail {
    pub from: String,    // SMTP envelope sender (MAIL FROM)
    pub to: Vec<String>, // SMTP envelope recipients (RCPT TO)
    pub data: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct Email {
    pub id: Uuid,
    pub message_id: Option<String>,
    pub subject: Option<String>,
    pub date: Option<DateTime<Utc>>,
    /// Header (name, value) pairs in message order.
    pub headers: Vec<(String, String)>,
    pub from: String,
    pub to: Vec<String>,
    pub size: u64,
    pub data: Vec<u8>,
    pub body_text: String,
    pub body_html: String,
    pub attachments: Vec<EmailAttachment>,
}

impl From<RawEmail> for Email {
    /// Parses the MIME message. CPU-bound: call from a blocking context.
    fn from(raw: RawEmail) -> Self {
        let mut email = Email {
            id: Uuid::new_v4(),
            message_id: None,
            subject: None,
            date: None,
            headers: Vec::new(),
            from: raw.from,
            to: raw.to,
            size: raw.data.len() as u64,
            data: Vec::new(),
            body_text: String::new(),
            body_html: String::new(),
            attachments: Vec::new(),
        };

        match MessageParser::default().parse(&raw.data) {
            Some(message) => {
                email.headers = message
                    .headers()
                    .iter()
                    .filter_map(|header| {
                        let value = std::str::from_utf8(header.raw_value()).ok()?;
                        Some((header.name().as_str().to_string(), value.to_string()))
                    })
                    .collect();
                email.body_text = message
                    .body_text(0)
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                email.body_html = message
                    .html_body()
                    .next()
                    // Only use if it's actually text/html content type
                    .filter(|part| part.is_content_type("text", "html"))
                    .and_then(|part| part.text())
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                email.attachments = collect_attachments(&message);
                email.date = message
                    .date()
                    .and_then(|dt| DateTime::from_timestamp(dt.to_timestamp(), 0));
                email.message_id = message.message_id().map(|s| s.to_string());
                email.subject = message.subject().map(|s| s.to_string());
            }
            None => warn!(component = "smtp", "Failed to parse mail for metadata"),
        }

        email.data = raw.data;
        email
    }
}

fn format_content_type(content_type: Option<mail_parser::ContentType<'_>>) -> Option<String> {
    content_type.map(|ct| {
        if let Some(subtype) = ct.subtype() {
            format!("{}/{}", ct.ctype(), subtype)
        } else {
            ct.ctype().to_string()
        }
    })
}

fn collect_attachments(message: &mail_parser::Message<'_>) -> Vec<EmailAttachment> {
    let mut attachments = Vec::new();

    // mail-parser 1.0 no longer lists inline media shown in both bodies (cid: images) or parts in
    // no list as attachments; keep them so no content is hidden from the user
    let parts = message.root().parts().filter(|part| {
        part.is_attachment() || matches!(part.role(), PartRole::MediaBody | PartRole::Dropped)
    });

    for attachment in parts {
        let filename = attachment.attachment_name().map(|s| s.to_string());

        let content_id = attachment.content_id().map(|cid| {
            cid.trim_start_matches('<')
                .trim_end_matches('>')
                .to_string()
        });

        let data = match attachment.kind() {
            PartKind::Binary | PartKind::InlineBinary => attachment.decoded().into_owned(),
            PartKind::Text | PartKind::Html => attachment
                .text()
                .map(|text| text.into_owned().into_bytes())
                .unwrap_or_default(),
            PartKind::Message(msg) => msg.raw().to_vec(),
            PartKind::Multipart => Vec::new(),
        };

        let content_type = format_content_type(attachment.content_type());
        let disposition = format_content_type(attachment.content_disposition());

        attachments.push(EmailAttachment {
            filename,
            content_type,
            data,
            content_id,
            disposition,
        });
    }

    attachments
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(raw: &str) -> Email {
        Email::from(RawEmail {
            from: String::new(),
            to: Vec::new(),
            data: raw.as_bytes().to_vec(),
        })
    }

    #[test]
    fn parses_non_utf8_body() {
        let mut raw =
            b"Subject: Hi\r\nContent-Type: text/plain; charset=iso-8859-1\r\n\r\nGr".to_vec();
        raw.extend_from_slice(&[0xFC, b'\r', b'\n']); // latin-1 "ü"
        let email = Email::from(RawEmail {
            from: String::new(),
            to: Vec::new(),
            data: raw.clone(),
        });
        assert_eq!(email.subject.as_deref(), Some("Hi"));
        assert!(email.body_text.starts_with("Grü"));
        assert_eq!(email.data, raw);
    }

    #[test]
    fn parses_multipart_attachment() {
        let raw = "\
Content-Type: multipart/mixed; boundary=\"BOUNDARY\"\r\n\
\r\n\
--BOUNDARY\r\n\
Content-Type: text/plain\r\n\
\r\n\
Hello\r\n\
--BOUNDARY\r\n\
Content-Type: text/plain\r\n\
Content-Disposition: attachment; filename=\"note.txt\"\r\n\
\r\n\
Attachment body\r\n\
--BOUNDARY--\r\n";
        let details = parse(raw);
        assert_eq!(details.attachments.len(), 1);
        let attachment = &details.attachments[0];
        assert_eq!(attachment.filename.as_deref(), Some("note.txt"));
        assert_eq!(attachment.content_type.as_deref(), Some("text/plain"));
        assert_eq!(attachment.data, b"Attachment body");
        assert!(details.message_id.is_none());
    }

    #[test]
    fn keeps_inline_cid_image_as_attachment() {
        let raw = "\
Content-Type: multipart/related; boundary=\"B\"\r\n\
\r\n\
--B\r\n\
Content-Type: text/html\r\n\
\r\n\
<img src=\"cid:logo\">\r\n\
--B\r\n\
Content-Type: image/png\r\n\
Content-ID: <logo>\r\n\
Content-Disposition: inline\r\n\
Content-Transfer-Encoding: base64\r\n\
\r\n\
aGk=\r\n\
--B--\r\n";
        let email = parse(raw);
        assert!(email.body_html.contains("cid:logo"));
        assert_eq!(email.attachments.len(), 1);
        assert_eq!(email.attachments[0].content_id.as_deref(), Some("logo"));
        assert_eq!(email.attachments[0].data, b"hi");
    }

    #[test]
    fn extracts_message_id_header() {
        let raw = "\
Message-ID: <1234@example.com>\r\n\
Content-Type: text/plain\r\n\
\r\n\
Body\r\n";
        let details = parse(raw);
        // mail-parser returns message-id without angle brackets
        assert_eq!(details.message_id.as_deref(), Some("1234@example.com"));
        assert!(details.attachments.is_empty());
    }
}
