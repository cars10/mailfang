use diesel::prelude::*;
use std::collections::HashMap;

use crate::db::search_query::{ParsedSearchQuery, SearchField, parse_search_query};
use crate::db::{EmailListPartial, EmailListRecord};
use crate::db::{ListQuery, vacuum_database};
use crate::{db::DbConnection, schema, web::error::DieselError};

const SUBJECT_SQL: &str = "emails.subject LIKE {p}";
const TEXT_SQL: &str = "emails.body_text LIKE {p}";
const HTML_SQL: &str = "emails.body_html LIKE {p}";
const FROM_SQL: &str = "(emails.envelope_from LIKE {p} OR EXISTS (SELECT 1 FROM headers WHERE headers.email_id = emails.id AND LOWER(headers.name) = 'from' AND headers.value LIKE {p}))";
const RECIPIENT_SQL: &str = "(EXISTS (SELECT 1 FROM email_envelope_recipients INNER JOIN envelope_recipients ON email_envelope_recipients.envelope_recipient_id = envelope_recipients.id WHERE email_envelope_recipients.email_id = emails.id AND envelope_recipients.email LIKE {p}) OR EXISTS (SELECT 1 FROM headers WHERE headers.email_id = emails.id AND LOWER(headers.name) IN ('to', 'cc', 'bcc') AND headers.value LIKE {p}))";
const ATTACHMENT_SQL: &str = "EXISTS (SELECT 1 FROM attachments WHERE attachments.email_id = emails.id AND attachments.filename LIKE {p})";
const DEFAULT_SQL: &str = "(emails.subject LIKE {p} OR emails.envelope_from LIKE {p} OR emails.body_text LIKE {p} OR EXISTS (SELECT 1 FROM email_envelope_recipients INNER JOIN envelope_recipients ON email_envelope_recipients.envelope_recipient_id = envelope_recipients.id WHERE email_envelope_recipients.email_id = emails.id AND envelope_recipients.email LIKE {p}) OR EXISTS (SELECT 1 FROM headers WHERE headers.email_id = emails.id AND LOWER(headers.name) IN ('from', 'to', 'cc', 'bcc') AND headers.value LIKE {p}))";

/// SQL literal for a "contains" LIKE match. The term is quote-escaped for the
/// string literal and `%`/`_`/`\` are escaped so they match literally.
fn like_pattern(term: &str) -> String {
    let escaped = term
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
        .replace('\'', "''");
    format!("'%{escaped}%' ESCAPE '\\'")
}

fn build_search_sql_condition(search_query: &ParsedSearchQuery) -> Option<String> {
    let field_parts = search_query.field_terms.iter().map(|term| {
        let template = match term.field {
            SearchField::Subject => SUBJECT_SQL,
            SearchField::From => FROM_SQL,
            SearchField::Recipient | SearchField::To => RECIPIENT_SQL,
            SearchField::Text => TEXT_SQL,
            SearchField::Html => HTML_SQL,
            SearchField::Attachment => ATTACHMENT_SQL,
        };
        (template, term.value.as_str())
    });
    let default_parts = search_query
        .default_terms
        .iter()
        .map(|term| (DEFAULT_SQL, term.as_str()));

    let parts: Vec<String> = field_parts
        .chain(default_parts)
        .map(|(template, value)| format!("({})", template.replace("{p}", &like_pattern(value))))
        .collect();

    (!parts.is_empty()).then(|| parts.join(" AND "))
}

/// Lists emails, optionally restricted to one envelope recipient.
pub fn get_emails(
    conn: &mut DbConnection,
    recipient: Option<&str>,
    query_params: &ListQuery,
) -> Result<(Vec<EmailListRecord>, u64), DieselError> {
    let search_sql = query_params
        .search
        .as_deref()
        .and_then(|search| build_search_sql_condition(&parse_search_query(search)));

    let build_query = || {
        use diesel::dsl::sql;
        use diesel::sql_types::Bool;

        let mut query = schema::emails::table.into_boxed();

        if let Some(recipient) = recipient {
            query = query.filter(
                schema::emails::id.eq_any(
                    schema::email_envelope_recipients::table
                        .inner_join(schema::envelope_recipients::table)
                        .filter(schema::envelope_recipients::email.eq(recipient))
                        .select(schema::email_envelope_recipients::email_id),
                ),
            );
        }

        if let Some(ref sql_condition) = search_sql {
            query = query.filter(sql::<Bool>(sql_condition));
        }

        query
    };

    let total_count: i64 = build_query().count().get_result(conn)?;
    let num_pages = (total_count as u64).div_ceil(query_params.per_page);

    let emails = build_query()
        .select(EmailListPartial::as_select())
        .order(schema::emails::created_at.desc())
        .offset(((query_params.page - 1) * query_params.per_page) as i64)
        .limit(query_params.per_page as i64)
        .load::<EmailListPartial>(conn)?;

    let email_ids: Vec<&str> = emails.iter().map(|e| e.id.as_str()).collect();
    let mut recipients_map = load_recipients_for_emails(conn, &email_ids)?;
    let mut to_headers_map = load_to_headers_for_emails(conn, &email_ids)?;

    let records = emails
        .into_iter()
        .map(|email| EmailListRecord {
            recipients: recipients_map.remove(&email.id).unwrap_or_default(),
            to_header: to_headers_map.remove(&email.id),
            id: email.id,
            subject: email.subject,
            date: email.date,
            created_at: email.created_at,
            envelope_from: email.envelope_from,
            read: email.read,
            has_attachments: email.has_attachments,
        })
        .collect();

    Ok((records, num_pages))
}

fn group_by_email(rows: Vec<(String, String)>) -> HashMap<String, Vec<String>> {
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    for (email_id, value) in rows {
        map.entry(email_id).or_default().push(value);
    }
    map
}

fn load_recipients_for_emails(
    conn: &mut DbConnection,
    email_ids: &[&str],
) -> Result<HashMap<String, Vec<String>>, DieselError> {
    let rows = schema::email_envelope_recipients::table
        .inner_join(schema::envelope_recipients::table)
        .filter(schema::email_envelope_recipients::email_id.eq_any(email_ids))
        .select((
            schema::email_envelope_recipients::email_id,
            schema::envelope_recipients::email,
        ))
        .load::<(String, String)>(conn)?;
    Ok(group_by_email(rows))
}

fn load_to_headers_for_emails(
    conn: &mut DbConnection,
    email_ids: &[&str],
) -> Result<HashMap<String, Vec<String>>, DieselError> {
    let rows = schema::headers::table
        .filter(
            schema::headers::email_id
                .eq_any(email_ids)
                .and(schema::headers::name.eq("To")),
        )
        .select((schema::headers::email_id, schema::headers::value))
        .load::<(String, String)>(conn)?;
    Ok(group_by_email(rows))
}

/// Returns true if this address has ever been an envelope recipient (row exists), including when
/// `email_count` is zero after all mail was deleted.
pub fn envelope_recipient_exists(
    conn: &mut DbConnection,
    recipient_email: &str,
) -> Result<bool, DieselError> {
    diesel::select(diesel::dsl::exists(
        schema::envelope_recipients::table
            .filter(schema::envelope_recipients::email.eq(recipient_email)),
    ))
    .get_result(conn)
}

pub fn delete_all_emails(conn: &mut DbConnection) -> Result<usize, DieselError> {
    let affected = conn.transaction::<_, DieselError, _>(|conn| {
        let affected = diesel::delete(schema::emails::table).execute(conn)?;

        if affected > 0 {
            diesel::update(schema::envelope_recipients::table)
                .set(schema::envelope_recipients::email_count.eq(0))
                .execute(conn)?;
        }

        Ok(affected)
    })?;

    // Cheap here since the tables are now empty; returns the freed space to the OS.
    if affected > 0 {
        vacuum_database(conn)?;
    }

    Ok(affected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn like_pattern_escapes_wildcards_and_quotes() {
        assert_eq!(like_pattern("50%"), r"'%50\%%' ESCAPE '\'");
        assert_eq!(like_pattern("a_b"), r"'%a\_b%' ESCAPE '\'");
        assert_eq!(like_pattern(r"o'r\x"), r"'%o''r\\x%' ESCAPE '\'");
    }

    #[test]
    fn search_condition_combines_terms_with_and() {
        let sql = build_search_sql_condition(&parse_search_query("subject:hi foo")).unwrap();
        assert!(sql.starts_with("(emails.subject LIKE '%hi%' ESCAPE '\\')"));
        assert!(sql.contains(") AND ("));
        assert!(build_search_sql_condition(&parse_search_query("  ")).is_none());
    }
}
