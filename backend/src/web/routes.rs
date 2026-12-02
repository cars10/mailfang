use axum::{Json, extract::State};

use crate::csp::inject_csp_meta_tag;
use crate::db::{ListParams, ListQuery};
use crate::web::error::WebError;
use crate::web::ws::{WebSocketEvent, WebSocketMessage};
use crate::web::{EmailListResponse, RenderedQueryParams};
use axum::{
    extract::{Path, Query},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};

use crate::db;
use crate::web::AppState;

/// Email content is untrusted: never let it run script on our origin.
/// `allow-same-origin` without `allow-scripts` only keeps `'self'` image URLs working.
const RENDERED_CSP: &str = "sandbox allow-same-origin allow-popups allow-popups-to-escape-sandbox; script-src 'none'; object-src 'none'";

pub async fn get_counts(
    State(state): State<AppState>,
) -> Result<Json<db::counts::EmailStats>, WebError> {
    let counts = state
        .db(|conn| Ok(db::counts::get_email_counts(conn)?))
        .await?;
    Ok(Json(counts))
}

pub async fn get_emails(
    State(state): State<AppState>,
    Query(params): Query<ListParams>,
) -> Result<Json<EmailListResponse>, WebError> {
    list_emails(state, None, params.into()).await
}

pub async fn get_emails_by_recipient(
    State(state): State<AppState>,
    Path(recipient): Path<String>,
    Query(params): Query<ListParams>,
) -> Result<Json<EmailListResponse>, WebError> {
    list_emails(state, Some(recipient), params.into()).await
}

async fn list_emails(
    state: AppState,
    recipient: Option<String>,
    query: ListQuery,
) -> Result<Json<EmailListResponse>, WebError> {
    let (emails, total_pages, counts, query) = state
        .db(move |conn| {
            if let Some(ref recipient) = recipient
                && !db::emails::envelope_recipient_exists(conn, recipient)?
            {
                return Err(WebError::NotFound);
            }
            let (emails, total_pages) = db::emails::get_emails(conn, recipient.as_deref(), &query)?;
            let counts = db::counts::get_email_counts(conn)?;
            Ok((emails, total_pages, counts, query))
        })
        .await?;

    Ok(Json(EmailListResponse {
        emails,
        counts,
        pagination: super::PaginationInfo::from_query(&query, total_pages),
    }))
}

pub async fn get_email(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<crate::db::EmailRecord>, WebError> {
    let (email, was_unread) = state
        .db(move |conn| {
            let mut email = db::email::get_email(conn, &id)?;
            let was_unread = !email.read;
            if was_unread {
                db::email::mark_email_read(conn, &id, true)?;
                email.read = true;
            }
            Ok((email, was_unread))
        })
        .await?;

    if was_unread {
        state
            .broadcast
            .send(WebSocketMessage {
                event: WebSocketEvent::EmailRead,
                email: Some(email.clone().into()),
                email_id: None,
                recipients: None,
            })
            .ok();
    }
    Ok(Json(email))
}

pub async fn delete_email(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, WebError> {
    if !state.demo_mode {
        let email_id = id.clone();
        let rows_affected = state
            .db(move |conn| Ok(db::email::delete_email(conn, &email_id)?))
            .await?;
        if rows_affected == 0 {
            return Err(WebError::NotFound);
        }
    }

    state
        .broadcast
        .send(WebSocketMessage {
            event: WebSocketEvent::EmailDeleted,
            email: None,
            email_id: Some(id),
            recipients: None,
        })
        .ok();
    Ok(StatusCode::NO_CONTENT)
}

pub async fn delete_emails(State(state): State<AppState>) -> Result<StatusCode, WebError> {
    if !state.demo_mode {
        state
            .db(|conn| Ok(db::emails::delete_all_emails(conn)?))
            .await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

pub async fn get_raw_email(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, WebError> {
    let email_id = id.clone();
    let raw_data = state
        .db(move |conn| Ok(db::email::get_raw_data(conn, &email_id)?))
        .await?;

    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("message/rfc822"),
    );

    let content_disposition = format!("attachment; filename=\"email-{}.eml\"", id);
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&content_disposition)
            .unwrap_or_else(|_| HeaderValue::from_static("attachment")),
    );

    Ok((headers, raw_data).into_response())
}

pub async fn get_rendered_email(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(params): Query<RenderedQueryParams>,
) -> Result<Response, WebError> {
    // Already normalized when the email was saved.
    let rendered_html = state
        .db(move |conn| Ok(db::email::get_rendered_data(conn, &id)?))
        .await?;

    // Default to blocking remote content unless explicitly allowed
    let html = if params.allow_remote_content.unwrap_or(false) {
        rendered_html
    } else {
        inject_csp_meta_tag(rendered_html)
    };

    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html"));
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(RENDERED_CSP),
    );

    Ok((headers, html).into_response())
}

pub async fn get_attachment(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, WebError> {
    let attachment = state
        .db(move |conn| Ok(db::attachment::get_attachment(conn, &id)?))
        .await?;

    let mut headers = HeaderMap::new();
    let content_type = attachment
        .content_type
        .as_deref()
        .unwrap_or("application/octet-stream");
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(content_type)
            .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    // Attacker-controlled HTML/SVG must not run script on our origin when opened.
    // Chrome refuses to show PDFs in sandboxed documents, and its viewer is isolated anyway.
    if !content_type.eq_ignore_ascii_case("application/pdf") {
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static("sandbox"),
        );
    }

    if let Some(filename) = &attachment.filename {
        let content_disposition = format!(
            "inline; filename=\"{}\"",
            filename.replace(['"', '\\'], "_")
        );
        headers.insert(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_str(&content_disposition)
                .unwrap_or_else(|_| HeaderValue::from_static("inline")),
        );
    }

    Ok((headers, attachment.data).into_response())
}
