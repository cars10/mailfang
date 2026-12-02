use crate::{
    compression,
    db::{DbConnection, DbError, EmailListRecord},
    html,
    models::{Attachment, Email, Header},
    schema, smtp,
};
use chrono::Utc;
use diesel::prelude::*;
use regex::{Captures, Regex};
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use uuid::Uuid;

static CID_SRC_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)src\s*=\s*(["']?)cid:([^"'\s>]+)"#).unwrap());
static BASE_TAG_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)<base[^>]*>").unwrap());

/// Rows per multi-row INSERT, well below SQLite's bound-variable limit.
const INSERT_CHUNK: usize = 500;

/// Stores the email and returns its list representation for broadcasting.
pub fn save_email(
    conn: &mut DbConnection,
    message: &smtp::Email,
) -> Result<EmailListRecord, DbError> {
    // CPU-heavy work (regex, compression) happens before the write transaction.
    let now = Utc::now().naive_utc();
    let email_id = message.id.to_string();
    let attachments = build_attachments(&email_id, &message.attachments, now)?;
    let rendered_body_html = process_html_body(&message.body_html, &attachments);
    let new_email = create_email_record(message, rendered_body_html, now)?;
    let headers: Vec<Header> = message
        .headers
        .iter()
        .map(|(name, value)| Header {
            id: Uuid::new_v4().to_string(),
            email_id: email_id.clone(),
            name: name.clone(),
            value: value.clone(),
            created_at: now,
        })
        .collect();
    // Duplicate RCPT TO would violate the (email_id, recipient_id) primary key.
    let mut seen = HashSet::new();
    let recipients: Vec<&str> = message
        .to
        .iter()
        .map(String::as_str)
        .filter(|r| !r.trim().is_empty() && seen.insert(*r))
        .collect();

    conn.transaction::<_, DbError, _>(|conn| {
        diesel::insert_into(schema::emails::table)
            .values(&new_email)
            .execute(conn)?;
        for recipient in &recipients {
            let recipient_id = get_or_create_recipient(conn, recipient)?;
            link_recipient_to_email(conn, &email_id, &recipient_id)?;
        }
        for chunk in attachments.chunks(INSERT_CHUNK) {
            diesel::insert_into(schema::attachments::table)
                .values(chunk)
                .execute(conn)?;
        }
        for chunk in headers.chunks(INSERT_CHUNK) {
            diesel::insert_into(schema::headers::table)
                .values(chunk)
                .execute(conn)?;
        }
        Ok(())
    })?;

    let to_header: Vec<String> = message
        .headers
        .iter()
        .filter(|(name, _)| name == "To")
        .map(|(_, value)| value.clone())
        .collect();

    Ok(EmailListRecord {
        id: email_id,
        subject: new_email.subject,
        date: new_email.date,
        created_at: now,
        envelope_from: new_email.envelope_from,
        read: false,
        has_attachments: new_email.has_attachments,
        recipients: recipients.into_iter().map(String::from).collect(),
        to_header: (!to_header.is_empty()).then_some(to_header),
    })
}

fn build_attachments(
    email_id: &str,
    attachments: &[smtp::EmailAttachment],
    now: chrono::NaiveDateTime,
) -> Result<Vec<Attachment>, DbError> {
    attachments
        .iter()
        .map(|attachment| {
            Ok(Attachment {
                id: Uuid::new_v4().to_string(),
                email_id: email_id.to_string(),
                filename: attachment.filename.clone(),
                content_type: attachment.content_type.clone(),
                compressed_data: compression::compress(&attachment.data)?,
                size: (attachment.data.len().min(i32::MAX as usize)) as i32,
                content_id: attachment.content_id.clone(),
                disposition: attachment.disposition.clone(),
                created_at: now,
            })
        })
        .collect()
}

fn process_html_body(body_html: &str, attachments: &[Attachment]) -> Option<String> {
    if body_html.is_empty() {
        return None;
    }

    let cid_map = build_cid_map(attachments);
    let processed_html = if cid_map.is_empty() {
        body_html.to_string()
    } else {
        CID_SRC_RE
            .replace_all(body_html, |caps: &Captures| {
                let quote = &caps[1];
                let cid = &caps[2];
                let cid_clean = cid.trim_start_matches('<').trim_end_matches('>');

                match cid_map.get(cid_clean).or_else(|| cid_map.get(cid)) {
                    Some(url) => format!("src={quote}{url}{quote}"),
                    None => caps[0].to_string(),
                }
            })
            .into_owned()
    };

    Some(add_base_tag(&html::normalize_html_document(
        &processed_html,
    )))
}

fn add_base_tag(html: &str) -> String {
    let base_tag = "<base target=\"_blank\">";

    if BASE_TAG_RE.is_match(html) {
        return BASE_TAG_RE.replace(html, base_tag).into_owned();
    }

    html::insert_into_head(html, base_tag)
}

fn build_cid_map(attachments: &[Attachment]) -> HashMap<String, String> {
    let mut cid_map = HashMap::new();

    for att in attachments {
        if let Some(ref cid) = att.content_id {
            let attachment_url = format!("/api/attachments/{}", att.id);
            let cid_clean = cid.trim_start_matches('<').trim_end_matches('>');
            cid_map.insert(cid_clean.to_string(), attachment_url.clone());
            if cid.starts_with('<') && cid.ends_with('>') {
                cid_map.insert(cid.clone(), attachment_url);
            }
        }
    }

    cid_map
}

fn create_email_record(
    message: &smtp::Email,
    rendered_body_html: Option<String>,
    now: chrono::NaiveDateTime,
) -> Result<Email, DbError> {
    Ok(Email {
        id: message.id.to_string(),
        message_id: message.message_id.clone(),
        subject: message.subject.clone(),
        date: message.date.map(|d| d.naive_utc()),
        envelope_from: message.from.clone(),
        size: (message.size.min(i32::MAX as u64)) as i32,
        compressed_data: compression::compress(&message.data)?,
        body_text: Some(message.body_text.clone()),
        body_html: Some(message.body_html.clone()),
        rendered_body_html,
        read: false,
        has_attachments: !message.attachments.is_empty(),
        created_at: now,
    })
}

fn get_or_create_recipient(conn: &mut DbConnection, email: &str) -> Result<String, DbError> {
    diesel::insert_or_ignore_into(schema::envelope_recipients::table)
        .values((
            schema::envelope_recipients::id.eq(Uuid::new_v4().to_string()),
            schema::envelope_recipients::email.eq(email),
            schema::envelope_recipients::email_count.eq(0),
        ))
        .execute(conn)?;

    Ok(schema::envelope_recipients::table
        .filter(schema::envelope_recipients::email.eq(email))
        .select(schema::envelope_recipients::id)
        .first::<String>(conn)?)
}

fn link_recipient_to_email(
    conn: &mut DbConnection,
    email_id: &str,
    recipient_id: &str,
) -> Result<(), DbError> {
    diesel::insert_into(schema::email_envelope_recipients::table)
        .values((
            schema::email_envelope_recipients::email_id.eq(email_id),
            schema::email_envelope_recipients::envelope_recipient_id.eq(recipient_id),
        ))
        .execute(conn)?;

    diesel::update(
        schema::envelope_recipients::table.filter(schema::envelope_recipients::id.eq(recipient_id)),
    )
    .set(schema::envelope_recipients::email_count.eq(
        diesel::dsl::sql::<diesel::sql_types::Integer>("email_count + 1"),
    ))
    .execute(conn)?;

    Ok(())
}
