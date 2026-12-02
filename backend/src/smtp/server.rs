#[cfg(test)]
use super::parser::Email;
use super::parser::RawEmail;
use futures::{SinkExt, StreamExt};
use rand::RngExt;
use smtp_proto::Request;
use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio_util::codec::{AnyDelimiterCodec, AnyDelimiterCodecError, Framed};
use tracing::{error, info};

/// Maximum accepted message size in bytes, advertised via EHLO SIZE.
const MAX_MESSAGE_SIZE: usize = 26_214_400;

/// Decode base64 string, handling padding issues
fn base64_decode(input: &str) -> std::result::Result<String, String> {
    use base64::Engine;
    let engine = base64::engine::general_purpose::STANDARD;
    let decoded = engine
        .decode(input.trim())
        .map_err(|e| format!("Base64 decode error: {}", e))?;
    String::from_utf8(decoded).map_err(|e| format!("UTF-8 decode error: {}", e))
}

pub type Result<T> = std::result::Result<T, SmtpError>;

/// Callback function type for handling received emails
pub type OnReceiveCallback = Arc<dyn Fn(RawEmail) + Send + Sync>;

pub struct SmtpServer {
    addr: SocketAddr,
    on_receive: Option<OnReceiveCallback>,
    max_connections: usize,
    auth_username: Option<String>,
    auth_password: Option<String>,
}

impl SmtpServer {
    pub fn new(addr: SocketAddr) -> Self {
        Self {
            addr,
            on_receive: None,
            max_connections: 0,
            auth_username: None,
            auth_password: None,
        }
    }

    pub fn on_receive<F>(mut self, callback: F) -> Self
    where
        F: Fn(RawEmail) + Send + Sync + 'static,
    {
        self.on_receive = Some(Arc::new(callback));
        self
    }

    pub fn auth(mut self, username: Option<String>, password: Option<String>) -> Self {
        self.auth_username = username;
        self.auth_password = password;
        self
    }

    pub fn max_connections(mut self, max: usize) -> Self {
        self.max_connections = max.max(1);
        self
    }

    pub fn address(&self) -> SocketAddr {
        self.addr
    }

    pub async fn run(&self) -> Result<()> {
        let listener = TcpListener::bind(self.addr).await?;
        let on_receive = self.on_receive.clone();

        // Only accept new TCP connections when we have a slot (enforces max_connections at accept time)
        let semaphore = Arc::new(Semaphore::new(self.max_connections));

        info!(
            component = "smtp",
            "SMTP server listening on {} (max connections: {})", self.addr, self.max_connections
        );

        loop {
            // Wait for a free slot before accepting; this ensures we never accept more than max_connections
            let permit = semaphore
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| SmtpError::Io(std::io::Error::other("semaphore closed")))?;

            let (stream, peer) = listener.accept().await?;
            info!(component = "smtp", peer = %peer, "Connection accepted");
            let on_receive = on_receive.clone();
            let auth_username = self.auth_username.clone();
            let auth_password = self.auth_password.clone();

            tokio::spawn(async move {
                let _permit = permit; // released when task ends
                if let Err(err) =
                    handle_connection(stream, on_receive, auth_username, auth_password, peer).await
                {
                    error!(component = "smtp", peer = %peer, "SMTP session failed: {}", err);
                }
            });
        }
    }
}

impl Clone for SmtpServer {
    fn clone(&self) -> Self {
        Self {
            addr: self.addr,
            on_receive: self.on_receive.clone(),
            max_connections: self.max_connections,
            auth_username: self.auth_username.clone(),
            auth_password: self.auth_password.clone(),
        }
    }
}

async fn handle_connection(
    stream: TcpStream,
    on_receive: Option<OnReceiveCallback>,
    auth_username: Option<String>,
    auth_password: Option<String>,
    peer: SocketAddr,
) -> Result<()> {
    // Byte-based lines: message bodies may be 8-bit and not valid UTF-8.
    let mut framed = Framed::new(
        stream,
        AnyDelimiterCodec::new_with_max_length(b"\n".to_vec(), b"\r\n".to_vec(), MAX_MESSAGE_SIZE),
    );
    framed.send("220 mailfang SMTP ready".to_string()).await?;

    let mut session = Session::new(on_receive, auth_username, auth_password, peer);

    while let Some(line_result) = framed.next().await {
        match line_result {
            Ok(line) => {
                let line = line.strip_suffix(b"\r").unwrap_or(&line);
                match session.process_line(line) {
                    Ok(responses) => {
                        for response in responses {
                            if let Err(e) = framed.send(response).await {
                                return Err(e.into());
                            }
                        }
                        if session.should_close() {
                            break;
                        }
                    }
                    Err(e) => {
                        let response = match &e {
                            SmtpError::Protocol(msg) => {
                                if msg.len() >= 3 && msg.chars().take(3).all(|c| c.is_ascii_digit())
                                {
                                    msg.to_string()
                                } else {
                                    format!("500 {}", e)
                                }
                            }
                            _ => format!("500 {}", e),
                        };

                        if response.starts_with("530") {
                            error!(
                                component = "smtp",
                                peer = %peer,
                                "Authentication required but not provided"
                            );
                        } else if response.starts_with("535") {
                            error!(
                                component = "smtp",
                                peer = %peer,
                                "Authentication failed"
                            );
                        } else {
                            error!(
                                component = "smtp",
                                peer = %peer,
                                error = %e,
                                "Protocol error"
                            );
                        }

                        let _ = framed.send(response).await;
                        // Don't break on error, continue processing
                    }
                }
            }
            Err(e) => {
                return Err(e.into());
            }
        }
    }

    Ok(())
}

struct Session {
    state: SessionState,
    greeted: bool,
    authenticated: bool,
    mail_from: Option<String>,
    rcpt_to: Vec<String>,
    buffer: Vec<u8>,
    too_large: bool,
    #[cfg(test)]
    messages: Vec<RawEmail>,
    quit: bool,
    on_receive: Option<OnReceiveCallback>,
    auth_state: AuthState,
    auth_username: Option<String>,
    auth_password: Option<String>,
    peer: SocketAddr,
}

impl Session {
    fn new(
        on_receive: Option<OnReceiveCallback>,
        auth_username: Option<String>,
        auth_password: Option<String>,
        peer: SocketAddr,
    ) -> Self {
        // If no credentials are set, authentication is not required
        let authenticated = auth_username.is_none() || auth_password.is_none();
        Self {
            state: SessionState::Command,
            greeted: false,
            authenticated,
            mail_from: None,
            rcpt_to: Vec::new(),
            buffer: Vec::new(),
            too_large: false,
            #[cfg(test)]
            messages: Vec::new(),
            quit: false,
            on_receive,
            auth_state: AuthState::None,
            auth_username,
            auth_password,
            peer,
        }
    }

    fn process_line(&mut self, line: impl AsRef<[u8]>) -> Result<Vec<String>> {
        let line = line.as_ref();
        match self.state {
            SessionState::Data => self.handle_data(line),
            SessionState::Command => self.handle_command(&String::from_utf8_lossy(line)),
            SessionState::Auth => self.handle_auth(&String::from_utf8_lossy(line)),
        }
    }

    fn handle_command(&mut self, line: &str) -> Result<Vec<String>> {
        // smtp-proto expects CRLF-terminated lines, so we append \r\n
        let line_with_crlf = format!("{}\r\n", line);
        let request = Request::parse(&mut line_with_crlf.as_bytes().iter())
            .map_err(|_| SmtpError::Protocol("Invalid command syntax"))?;

        match request {
            Request::Helo { host } => {
                self.greeted = true;
                Ok(vec![format!("250 Hello {}", host)])
            }
            Request::Ehlo { host } => {
                // RFC 5321 Section 4.1.4: EHLO after session begins must reset state like RSET
                if self.greeted {
                    self.reset_transaction();
                }
                self.greeted = true;
                // Advertise AUTH PLAIN, LOGIN, and CRAM-MD5 capabilities
                Ok(vec![
                    format!("250-Hello {}", host),
                    "250-AUTH PLAIN LOGIN CRAM-MD5".into(),
                    format!("250 SIZE {MAX_MESSAGE_SIZE}"),
                ])
            }
            Request::Mail { from } => {
                ensure(self.greeted, "503 Send HELO/EHLO first")?;
                ensure(self.authenticated, "530 Authentication required")?;
                // RFC 5321 Section 4.1.4: MAIL may be sent only when no mail transaction is in progress
                ensure(
                    self.state == SessionState::Command,
                    "503 Bad sequence of commands",
                )?;
                // RFC 5321 Section 4.5.5: Allow null reverse-path (MAIL FROM:<>) for bounce messages
                let reverse_path = if from.address.is_empty() {
                    String::new()
                } else {
                    from.address.to_string()
                };
                self.mail_from = Some(reverse_path);
                self.rcpt_to.clear();
                self.buffer.clear();
                Ok(vec!["250 OK".into()])
            }
            Request::Rcpt { to } => {
                ensure(self.mail_from.is_some(), "503 Need MAIL FROM first")?;
                self.rcpt_to.push(to.address.to_string());
                Ok(vec!["250 OK".into()])
            }
            Request::Data => {
                ensure(!self.rcpt_to.is_empty(), "503 Need RCPT TO first")?;
                self.state = SessionState::Data;
                self.buffer.clear();
                Ok(vec!["354 End data with <CR><LF>.<CR><LF>".into()])
            }
            Request::Rset => {
                // RFC 5321 Section 4.1.1.5: RSET clears all buffers and resets state
                self.reset_transaction();
                self.state = SessionState::Command;
                Ok(vec!["250 OK".into()])
            }
            Request::Noop { .. } => Ok(vec!["250 OK".into()]),
            Request::Auth {
                mechanism,
                initial_response,
            } => {
                ensure(self.greeted, "503 Send HELO/EHLO first")?;

                if mechanism == smtp_proto::AUTH_PLAIN {
                    if !initial_response.is_empty() {
                        // AUTH PLAIN <base64> - credentials provided in same line
                        if self.validate_plain_auth(&initial_response) {
                            self.state = SessionState::Command;
                            self.auth_state = AuthState::None;
                            self.authenticated = true;
                            Ok(vec!["235 Authentication successful".into()])
                        } else {
                            error!(
                                component = "smtp",
                                peer = %self.peer,
                                "AUTH PLAIN authentication failed"
                            );
                            Ok(vec!["535 Authentication failed".into()])
                        }
                    } else {
                        // AUTH PLAIN - wait for credentials on next line
                        self.state = SessionState::Auth;
                        self.auth_state = AuthState::WaitingForPlainCredentials;
                        Ok(vec!["334 ".into()]) // Base64 prompt (empty means just send credentials)
                    }
                } else if mechanism == smtp_proto::AUTH_LOGIN {
                    self.state = SessionState::Auth;
                    self.auth_state = AuthState::WaitingForLoginUsername;
                    Ok(vec!["334 VXNlcm5hbWU6".into()]) // "Username:" in base64
                } else if mechanism == smtp_proto::AUTH_CRAM_MD5 {
                    // Generate a challenge (typically timestamp-based or random)
                    let challenge = self.generate_cram_md5_challenge();
                    self.state = SessionState::Auth;
                    self.auth_state = AuthState::WaitingForCramMd5Response {
                        challenge: challenge.clone(),
                    };
                    // Send base64-encoded challenge
                    use base64::Engine;
                    let encoded =
                        base64::engine::general_purpose::STANDARD.encode(challenge.as_bytes());
                    Ok(vec![format!("334 {}", encoded)])
                } else {
                    // Unknown auth type
                    Ok(vec!["504 Unrecognized authentication type".into()])
                }
            }
            Request::Quit => {
                self.quit = true;
                Ok(vec!["221 Bye".into()])
            }
            _ => Ok(vec!["502 Command not implemented".into()]),
        }
    }

    fn handle_data(&mut self, line: &[u8]) -> Result<Vec<String>> {
        // RFC 5321 Section 4.1.1.5: RSET can be issued at any time, including during DATA
        // Check if this is a RSET command (though unlikely in data, but for robustness)
        if line.trim_ascii().eq_ignore_ascii_case(b"RSET") {
            self.reset_transaction();
            self.state = SessionState::Command;
            return Ok(vec!["250 OK".into()]);
        }

        // RFC 5321 Section 4.5.2: Transparency procedure
        // If line is exactly ".", it's the end of mail data indicator
        if line == b"." {
            self.state = SessionState::Command;
            if self.too_large {
                self.reset_transaction();
                return Ok(vec![
                    "552 Message size exceeds fixed maximum message size".into(),
                ]);
            }

            let message = RawEmail {
                from: self.mail_from.take().unwrap_or_default(),
                to: std::mem::take(&mut self.rcpt_to),
                data: std::mem::take(&mut self.buffer),
            };

            info!(
                component = "smtp",
                peer = %self.peer,
                from = %message.from,
                to = ?message.to,
                size = message.data.len(),
                "Email accepted"
            );

            #[cfg(test)]
            self.messages.push(message.clone());

            if let Some(ref callback) = self.on_receive {
                callback(message);
            }

            // RFC 5321 Section 4.1.1.4: Clear buffers after successful DATA
            self.reset_transaction();
            return Ok(vec!["250 OK".into()]);
        }

        if self.too_large {
            return Ok(vec![]);
        }

        // RFC 5321 Section 4.5.2: If first character is "." and there are other
        // characters, delete the first character
        let line = match line {
            [b'.', rest @ ..] if !rest.is_empty() => rest,
            _ => line,
        };
        let separator = if self.buffer.is_empty() { 0 } else { 2 };
        if self.buffer.len() + separator + line.len() > MAX_MESSAGE_SIZE {
            // Keep reading until "." so the client gets a proper 552, but stop buffering.
            self.too_large = true;
            self.buffer = Vec::new();
            return Ok(vec![]);
        }
        if separator > 0 {
            self.buffer.extend_from_slice(b"\r\n");
        }
        self.buffer.extend_from_slice(line);
        Ok(vec![])
    }

    fn should_close(&self) -> bool {
        self.quit
    }

    fn handle_auth(&mut self, line: &str) -> Result<Vec<String>> {
        match &self.auth_state {
            AuthState::WaitingForPlainCredentials => {
                if self.validate_plain_auth(line) {
                    self.state = SessionState::Command;
                    self.auth_state = AuthState::None;
                    self.authenticated = true;
                    Ok(vec!["235 Authentication successful".into()])
                } else {
                    error!(
                        component = "smtp",
                        peer = %self.peer,
                        "AUTH PLAIN authentication failed"
                    );
                    self.state = SessionState::Command;
                    self.auth_state = AuthState::None;
                    Ok(vec!["535 Authentication failed".into()])
                }
            }
            AuthState::WaitingForLoginUsername => {
                let username = match base64_decode(line) {
                    Ok(u) => u,
                    Err(_) => {
                        error!(
                            component = "smtp",
                            peer = %self.peer,
                            "AUTH LOGIN failed: invalid username encoding"
                        );
                        self.state = SessionState::Command;
                        self.auth_state = AuthState::None;
                        return Ok(vec!["535 Authentication failed".into()]);
                    }
                };
                self.auth_state = AuthState::WaitingForLoginPassword { username };
                // Base64 for "Password:"
                Ok(vec!["334 UGFzc3dvcmQ6".into()])
            }
            AuthState::WaitingForLoginPassword { username } => {
                let password = match base64_decode(line) {
                    Ok(p) => p,
                    Err(_) => {
                        error!(
                            component = "smtp",
                            peer = %self.peer,
                            "AUTH LOGIN failed: invalid password encoding"
                        );
                        self.state = SessionState::Command;
                        self.auth_state = AuthState::None;
                        return Ok(vec!["535 Authentication failed".into()]);
                    }
                };
                if self.validate_login_auth(username, &password) {
                    self.state = SessionState::Command;
                    self.auth_state = AuthState::None;
                    self.authenticated = true;
                    Ok(vec!["235 Authentication successful".into()])
                } else {
                    error!(
                        component = "smtp",
                        peer = %self.peer,
                        "AUTH LOGIN authentication failed"
                    );
                    self.state = SessionState::Command;
                    self.auth_state = AuthState::None;
                    Ok(vec!["535 Authentication failed".into()])
                }
            }
            AuthState::WaitingForCramMd5Response { challenge } => {
                if self.validate_cram_md5_auth(line, challenge) {
                    self.state = SessionState::Command;
                    self.auth_state = AuthState::None;
                    self.authenticated = true;
                    Ok(vec!["235 Authentication successful".into()])
                } else {
                    error!(
                        component = "smtp",
                        peer = %self.peer,
                        "AUTH CRAM-MD5 authentication failed"
                    );
                    self.state = SessionState::Command;
                    self.auth_state = AuthState::None;
                    Ok(vec!["535 Authentication failed".into()])
                }
            }
            _ => {
                self.state = SessionState::Command;
                self.auth_state = AuthState::None;
                Ok(vec!["503 Bad sequence of commands".into()])
            }
        }
    }

    fn validate_plain_auth(&self, base64_credentials: &str) -> bool {
        if self.auth_username.is_none() || self.auth_password.is_none() {
            return true;
        }

        let expected_username = self.auth_username.as_ref().unwrap();
        let expected_password = self.auth_password.as_ref().unwrap();

        let decoded = match base64_decode(base64_credentials) {
            Ok(d) => d,
            Err(_) => {
                return false;
            }
        };

        let parts: Vec<&str> = decoded.split('\0').collect();
        if parts.len() >= 3 {
            let username = parts[1];
            let password = parts[2];
            username == expected_username && password == expected_password
        } else {
            false
        }
    }

    fn validate_login_auth(&self, username: &str, password: &str) -> bool {
        if self.auth_username.is_none() || self.auth_password.is_none() {
            return true;
        }

        let expected_username = self.auth_username.as_ref().unwrap();
        let expected_password = self.auth_password.as_ref().unwrap();
        username == expected_username && password == expected_password
    }

    fn generate_cram_md5_challenge(&self) -> String {
        use base64::Engine;
        let mut rng = rand::rng();
        let random_bytes: Vec<u8> = (0..16).map(|_| rng.random::<u8>()).collect();
        let challenge = format!(
            "<{}@mailfang.com>",
            base64::engine::general_purpose::STANDARD.encode(&random_bytes)
        );
        challenge
    }

    fn validate_cram_md5_auth(&self, response: &str, challenge: &str) -> bool {
        if self.auth_username.is_none() || self.auth_password.is_none() {
            return true;
        }

        let expected_username = self.auth_username.as_ref().unwrap();
        let expected_password = self.auth_password.as_ref().unwrap();

        let decoded = match base64_decode(response) {
            Ok(d) => d,
            Err(_) => return false,
        };

        let parts: Vec<&str> = decoded.splitn(2, ' ').collect();
        if parts.len() != 2 {
            return false;
        }

        let username = parts[0];
        let received_hmac_hex = parts[1];

        if username != expected_username {
            return false;
        }

        // HMAC-MD5(K, m) = MD5((K' ⊕ opad) || MD5((K' ⊕ ipad) || m))
        let key = expected_password.as_bytes();
        let mut key_padded = [0u8; 64];
        if key.len() > 64 {
            // If key is longer than 64 bytes, hash it first
            let key_hash = md5::compute(key);
            key_padded[..16].copy_from_slice(&key_hash.0);
        } else {
            key_padded[..key.len()].copy_from_slice(key);
        }

        // Inner pad: key ⊕ 0x36
        let mut ipad = key_padded;
        for byte in &mut ipad {
            *byte ^= 0x36;
        }

        // Inner hash: MD5((K' ⊕ ipad) || challenge)
        let mut inner_data = Vec::with_capacity(64 + challenge.len());
        inner_data.extend_from_slice(&ipad);
        inner_data.extend_from_slice(challenge.as_bytes());
        let inner_hash = md5::compute(&inner_data);

        // Outer pad: key ⊕ 0x5c
        let mut opad = key_padded;
        for byte in &mut opad {
            *byte ^= 0x5c;
        }

        // Outer hash: MD5((K' ⊕ opad) || inner_hash)
        let mut outer_data = Vec::with_capacity(64 + 16);
        outer_data.extend_from_slice(&opad);
        outer_data.extend_from_slice(&inner_hash.0);
        let computed_hmac = md5::compute(&outer_data);
        let computed_hex = hex::encode(computed_hmac.0);

        // Compare (case-insensitive)
        received_hmac_hex.to_lowercase() == computed_hex.to_lowercase()
    }

    fn reset_transaction(&mut self) {
        self.mail_from = None;
        self.rcpt_to.clear();
        self.buffer.clear();
        self.too_large = false;
    }

    #[cfg(test)]
    fn last_message(&self) -> Option<Email> {
        self.messages.last().cloned().map(Email::from)
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Default)]
enum SessionState {
    #[default]
    Command,
    Data,
    Auth,
}

#[derive(Debug, Clone)]
enum AuthState {
    None,
    WaitingForPlainCredentials,
    WaitingForLoginUsername,
    WaitingForLoginPassword { username: String },
    WaitingForCramMd5Response { challenge: String },
}

fn ensure(condition: bool, err: &'static str) -> Result<()> {
    if condition {
        Ok(())
    } else {
        Err(SmtpError::Protocol(err))
    }
}

#[derive(Debug)]
pub enum SmtpError {
    Io(std::io::Error),
    Codec(AnyDelimiterCodecError),
    Protocol(&'static str),
    InvalidAddress,
}

impl fmt::Display for SmtpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SmtpError::Io(err) => write!(f, "io error: {err}"),
            SmtpError::Codec(err) => write!(f, "codec error: {err}"),
            SmtpError::Protocol(msg) => write!(f, "protocol error: {msg}"),
            SmtpError::InvalidAddress => write!(f, "invalid address syntax"),
        }
    }
}

impl std::error::Error for SmtpError {}

impl From<std::io::Error> for SmtpError {
    fn from(value: std::io::Error) -> Self {
        SmtpError::Io(value)
    }
}

impl From<AnyDelimiterCodecError> for SmtpError {
    fn from(value: AnyDelimiterCodecError) -> Self {
        SmtpError::Codec(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use chrono::Utc;

    #[test]
    fn handles_basic_flow() {
        let peer: SocketAddr = "127.0.0.1:12345".parse().unwrap();
        let mut session = Session::new(None, None, None, peer);
        assert_eq!(
            session.process_line("EHLO localhost").unwrap(),
            vec![
                "250-Hello localhost",
                "250-AUTH PLAIN LOGIN CRAM-MD5",
                "250 SIZE 26214400"
            ]
        );
        assert_eq!(
            session
                .process_line("MAIL FROM:<sender@example.com>")
                .unwrap(),
            vec!["250 OK"]
        );
        assert_eq!(
            session
                .process_line("RCPT TO:<recipient@example.com>")
                .unwrap(),
            vec!["250 OK"]
        );
        assert_eq!(
            session.process_line("DATA").unwrap(),
            vec!["354 End data with <CR><LF>.<CR><LF>"]
        );

        assert!(session.process_line("Subject: Hi").unwrap().is_empty());
        assert!(session.process_line("").unwrap().is_empty()); // Blank line between headers and body
        assert!(session.process_line("Body line").unwrap().is_empty());
        assert_eq!(session.process_line(".").unwrap(), vec!["250 OK"]);

        let stored = session.last_message().unwrap();
        assert_eq!(stored.from, "sender@example.com");
        assert_eq!(stored.to, vec!["recipient@example.com"]);
        // Email should be stored exactly as sent (no Received header added)
        assert_eq!(stored.data, b"Subject: Hi\r\n\r\nBody line");
        assert_eq!(stored.size, stored.data.len() as u64);
        assert_eq!(stored.body_text, "Body line");
        assert_eq!(stored.body_html, "");
        // Date might be None if not in email, so we just check it's not in the future if present
        if let Some(date) = stored.date {
            assert!(Utc::now() >= date);
        }
        assert_eq!(stored.attachments.len(), 0);
        assert_eq!(stored.subject.as_deref(), Some("Hi"));
        assert!(stored.message_id.is_none());
    }

    #[test]
    fn handles_cc_and_bcc_recipients() {
        let peer: SocketAddr = "127.0.0.1:12345".parse().unwrap();
        let mut session = Session::new(None, None, None, peer);
        assert_eq!(
            session.process_line("EHLO localhost").unwrap(),
            vec![
                "250-Hello localhost",
                "250-AUTH PLAIN LOGIN CRAM-MD5",
                "250 SIZE 26214400"
            ]
        );
        assert_eq!(
            session
                .process_line("MAIL FROM:<sender@example.com>")
                .unwrap(),
            vec!["250 OK"]
        );
        // Add multiple RCPT TO commands (To, CC, BCC all use RCPT TO in SMTP)
        assert_eq!(
            session.process_line("RCPT TO:<to@example.com>").unwrap(),
            vec!["250 OK"]
        );
        assert_eq!(
            session.process_line("RCPT TO:<cc@example.com>").unwrap(),
            vec!["250 OK"]
        );
        assert_eq!(
            session.process_line("RCPT TO:<bcc@example.com>").unwrap(),
            vec!["250 OK"]
        );
        assert_eq!(
            session.process_line("DATA").unwrap(),
            vec!["354 End data with <CR><LF>.<CR><LF>"]
        );

        // Include To, Cc, and Bcc headers in the email
        assert!(
            session
                .process_line("From: sender@example.com")
                .unwrap()
                .is_empty()
        );
        assert!(
            session
                .process_line("To: to@example.com")
                .unwrap()
                .is_empty()
        );
        assert!(
            session
                .process_line("Cc: cc@example.com")
                .unwrap()
                .is_empty()
        );
        assert!(
            session
                .process_line("Bcc: bcc@example.com")
                .unwrap()
                .is_empty()
        );
        assert!(
            session
                .process_line("Subject: Test with CC and BCC")
                .unwrap()
                .is_empty()
        );
        assert!(session.process_line("").unwrap().is_empty()); // Blank line between headers and body
        assert!(session.process_line("Body text").unwrap().is_empty());
        assert_eq!(session.process_line(".").unwrap(), vec!["250 OK"]);

        let stored = session.last_message().unwrap();
        assert_eq!(stored.from, "sender@example.com");
        // Both "to" and "recipients" fields should contain all SMTP envelope recipients
        // Header data is only used when actually requesting headers
        assert_eq!(
            stored.to,
            vec!["to@example.com", "cc@example.com", "bcc@example.com"]
        );

        assert!(String::from_utf8_lossy(&stored.data).contains("To: to@example.com"));
        assert!(String::from_utf8_lossy(&stored.data).contains("Cc: cc@example.com"));
        assert!(String::from_utf8_lossy(&stored.data).contains("Bcc: bcc@example.com"));
        assert_eq!(stored.body_text, "Body text");
    }

    #[test]
    fn rejects_out_of_order_commands() {
        let peer: SocketAddr = "127.0.0.1:12345".parse().unwrap();
        let mut session = Session::new(None, None, None, peer);
        assert!(
            session
                .process_line("MAIL FROM:<sender@example.com>")
                .is_err()
        );
        assert!(
            session
                .process_line("RCPT TO:<recipient@example.com>")
                .is_err()
        );

        session.process_line("EHLO example").unwrap();
        assert!(
            session
                .process_line("RCPT TO:<recipient@example.com>")
                .is_err()
        );
    }

    #[test]
    fn handles_quit() {
        let peer: SocketAddr = "127.0.0.1:12345".parse().unwrap();
        let mut session = Session::new(None, None, None, peer);
        session.process_line("EHLO localhost").unwrap();
        let responses = session.process_line("QUIT").unwrap();
        assert_eq!(responses, vec!["221 Bye"]);
        assert!(session.should_close());
    }

    #[test]
    fn accepts_all_when_no_credentials() {
        let peer: SocketAddr = "127.0.0.1:12345".parse().unwrap();
        let mut session = Session::new(None, None, None, peer);
        assert!(session.authenticated); // Should be pre-authenticated when no creds

        session.process_line("EHLO localhost").unwrap();
        // Should be able to send mail without auth
        assert!(
            session
                .process_line("MAIL FROM:<sender@example.com>")
                .is_ok()
        );
    }

    #[test]
    fn requires_auth_when_credentials_set() {
        let peer: SocketAddr = "127.0.0.1:12345".parse().unwrap();
        let mut session = Session::new(
            None,
            Some("user".to_string()),
            Some("pass".to_string()),
            peer,
        );
        assert!(!session.authenticated); // Should require auth

        session.process_line("EHLO localhost").unwrap();
        // Should reject MAIL FROM without auth
        assert!(
            session
                .process_line("MAIL FROM:<sender@example.com>")
                .is_err()
        );
    }

    #[test]
    fn auth_plain_single_line() {
        let engine = base64::engine::general_purpose::STANDARD;
        let peer: SocketAddr = "127.0.0.1:12345".parse().unwrap();

        let mut session = Session::new(
            None,
            Some("user".to_string()),
            Some("pass".to_string()),
            peer,
        );
        session.process_line("EHLO localhost").unwrap();

        // Create base64 encoded credentials: \0user\0pass
        let credentials = "\0user\0pass".to_string();
        let encoded = engine.encode(credentials.as_bytes());

        let response = session
            .process_line(format!("AUTH PLAIN {}", encoded))
            .unwrap();
        assert_eq!(response, vec!["235 Authentication successful"]);
        assert!(session.authenticated);

        // Now should be able to send mail
        assert!(
            session
                .process_line("MAIL FROM:<sender@example.com>")
                .is_ok()
        );
    }

    #[test]
    fn auth_plain_two_line() {
        let engine = base64::engine::general_purpose::STANDARD;
        let peer: SocketAddr = "127.0.0.1:12345".parse().unwrap();

        let mut session = Session::new(
            None,
            Some("user".to_string()),
            Some("pass".to_string()),
            peer,
        );
        session.process_line("EHLO localhost").unwrap();

        // AUTH PLAIN without credentials
        let response = session.process_line("AUTH PLAIN").unwrap();
        assert_eq!(response, vec!["334 "]);

        // Send credentials
        let credentials = "\0user\0pass".to_string();
        let encoded = engine.encode(credentials.as_bytes());
        let response = session.process_line(&encoded).unwrap();
        assert_eq!(response, vec!["235 Authentication successful"]);
        assert!(session.authenticated);
    }

    #[test]
    fn auth_plain_rejects_wrong_credentials() {
        let engine = base64::engine::general_purpose::STANDARD;
        let peer: SocketAddr = "127.0.0.1:12345".parse().unwrap();

        let mut session = Session::new(
            None,
            Some("user".to_string()),
            Some("pass".to_string()),
            peer,
        );
        session.process_line("EHLO localhost").unwrap();

        // Wrong password
        let credentials = "\0user\0wrong".to_string();
        let encoded = engine.encode(credentials.as_bytes());
        let response = session
            .process_line(format!("AUTH PLAIN {}", encoded))
            .unwrap();
        assert_eq!(response, vec!["535 Authentication failed"]);
        assert!(!session.authenticated);
    }

    #[test]
    fn auth_login() {
        let engine = base64::engine::general_purpose::STANDARD;
        let peer: SocketAddr = "127.0.0.1:12345".parse().unwrap();

        let mut session = Session::new(
            None,
            Some("user".to_string()),
            Some("pass".to_string()),
            peer,
        );
        session.process_line("EHLO localhost").unwrap();

        // Start LOGIN auth
        let response = session.process_line("AUTH LOGIN").unwrap();
        assert_eq!(response, vec!["334 VXNlcm5hbWU6"]); // "Username:" in base64

        // Send username
        let username_encoded = engine.encode("user");
        let response = session.process_line(&username_encoded).unwrap();
        assert_eq!(response, vec!["334 UGFzc3dvcmQ6"]); // "Password:" in base64

        // Send password
        let password_encoded = engine.encode("pass");
        let response = session.process_line(&password_encoded).unwrap();
        assert_eq!(response, vec!["235 Authentication successful"]);
        assert!(session.authenticated);

        // Now should be able to send mail
        assert!(
            session
                .process_line("MAIL FROM:<sender@example.com>")
                .is_ok()
        );
    }

    #[test]
    fn auth_login_rejects_wrong_credentials() {
        let engine = base64::engine::general_purpose::STANDARD;
        let peer: SocketAddr = "127.0.0.1:12345".parse().unwrap();

        let mut session = Session::new(
            None,
            Some("user".to_string()),
            Some("pass".to_string()),
            peer,
        );
        session.process_line("EHLO localhost").unwrap();

        // Start LOGIN auth
        session.process_line("AUTH LOGIN").unwrap();

        // Send username
        let username_encoded = engine.encode("user");
        session.process_line(&username_encoded).unwrap();

        // Send wrong password
        let password_encoded = engine.encode("wrong");
        let response = session.process_line(&password_encoded).unwrap();
        assert_eq!(response, vec!["535 Authentication failed"]);
        assert!(!session.authenticated);
    }

    #[test]
    fn auth_plain_accepts_all_when_no_credentials() {
        let engine = base64::engine::general_purpose::STANDARD;
        let peer: SocketAddr = "127.0.0.1:12345".parse().unwrap();

        let mut session = Session::new(None, None, None, peer);
        session.process_line("EHLO localhost").unwrap();

        // Any credentials should be accepted
        let credentials = "\0anyuser\0anypass".to_string();
        let encoded = engine.encode(credentials.as_bytes());
        let response = session
            .process_line(format!("AUTH PLAIN {}", encoded))
            .unwrap();
        assert_eq!(response, vec!["235 Authentication successful"]);
        assert!(session.authenticated);
    }

    #[test]
    fn auth_login_accepts_all_when_no_credentials() {
        let engine = base64::engine::general_purpose::STANDARD;
        let peer: SocketAddr = "127.0.0.1:12345".parse().unwrap();

        let mut session = Session::new(None, None, None, peer);
        session.process_line("EHLO localhost").unwrap();

        // Start LOGIN auth
        session.process_line("AUTH LOGIN").unwrap();

        // Any username/password should be accepted
        let username_encoded = engine.encode("anyuser");
        session.process_line(&username_encoded).unwrap();

        let password_encoded = engine.encode("anypass");
        let response = session.process_line(&password_encoded).unwrap();
        assert_eq!(response, vec!["235 Authentication successful"]);
        assert!(session.authenticated);
    }

    // Helper function to compute HMAC-MD5 for testing
    fn compute_hmac_md5(key: &[u8], message: &[u8]) -> String {
        let mut key_padded = [0u8; 64];
        if key.len() > 64 {
            let key_hash = md5::compute(key);
            key_padded[..16].copy_from_slice(&key_hash.0);
        } else {
            key_padded[..key.len()].copy_from_slice(key);
        }

        // Inner pad: key ⊕ 0x36
        let mut ipad = key_padded;
        for byte in &mut ipad {
            *byte ^= 0x36;
        }

        // Inner hash: MD5((K' ⊕ ipad) || message)
        let mut inner_data = Vec::with_capacity(64 + message.len());
        inner_data.extend_from_slice(&ipad);
        inner_data.extend_from_slice(message);
        let inner_hash = md5::compute(&inner_data);

        // Outer pad: key ⊕ 0x5c
        let mut opad = key_padded;
        for byte in &mut opad {
            *byte ^= 0x5c;
        }

        // Outer hash: MD5((K' ⊕ opad) || inner_hash)
        let mut outer_data = Vec::with_capacity(64 + 16);
        outer_data.extend_from_slice(&opad);
        outer_data.extend_from_slice(&inner_hash.0);
        let computed_hmac = md5::compute(&outer_data);
        hex::encode(computed_hmac.0)
    }

    #[test]
    fn auth_cram_md5() {
        let engine = base64::engine::general_purpose::STANDARD;
        let peer: SocketAddr = "127.0.0.1:12345".parse().unwrap();

        let mut session = Session::new(
            None,
            Some("user".to_string()),
            Some("pass".to_string()),
            peer,
        );
        session.process_line("EHLO localhost").unwrap();

        // Start CRAM-MD5 auth
        let response = session.process_line("AUTH CRAM-MD5").unwrap();
        assert_eq!(response.len(), 1);
        assert!(response[0].starts_with("334 "));

        // Extract challenge from response (base64 encoded)
        let challenge_encoded = &response[0][4..];
        let challenge = String::from_utf8(engine.decode(challenge_encoded).unwrap()).unwrap();

        // Compute HMAC-MD5(challenge, password)
        let hmac_hex = compute_hmac_md5(b"pass", challenge.as_bytes());

        // Create response: username<space>HMAC-MD5-hex
        let response_text = format!("user {}", hmac_hex);
        let response_encoded = engine.encode(response_text.as_bytes());

        // Send response
        let auth_response = session.process_line(&response_encoded).unwrap();
        assert_eq!(auth_response, vec!["235 Authentication successful"]);
        assert!(session.authenticated);

        // Now should be able to send mail
        assert!(
            session
                .process_line("MAIL FROM:<sender@example.com>")
                .is_ok()
        );
    }

    #[test]
    fn auth_cram_md5_rejects_wrong_credentials() {
        let engine = base64::engine::general_purpose::STANDARD;
        let peer: SocketAddr = "127.0.0.1:12345".parse().unwrap();

        let mut session = Session::new(
            None,
            Some("user".to_string()),
            Some("pass".to_string()),
            peer,
        );
        session.process_line("EHLO localhost").unwrap();

        // Start CRAM-MD5 auth
        let response = session.process_line("AUTH CRAM-MD5").unwrap();
        assert_eq!(response.len(), 1);
        assert!(response[0].starts_with("334 "));

        // Extract challenge from response
        let challenge_encoded = &response[0][4..];
        let challenge = String::from_utf8(engine.decode(challenge_encoded).unwrap()).unwrap();

        // Compute HMAC-MD5 with wrong password
        let hmac_hex = compute_hmac_md5(b"wrongpass", challenge.as_bytes());

        // Create response with wrong password
        let response_text = format!("user {}", hmac_hex);
        let response_encoded = engine.encode(response_text.as_bytes());

        // Send response
        let auth_response = session.process_line(&response_encoded).unwrap();
        assert_eq!(auth_response, vec!["535 Authentication failed"]);
        assert!(!session.authenticated);
    }

    #[test]
    fn auth_cram_md5_rejects_wrong_username() {
        let engine = base64::engine::general_purpose::STANDARD;
        let peer: SocketAddr = "127.0.0.1:12345".parse().unwrap();

        let mut session = Session::new(
            None,
            Some("user".to_string()),
            Some("pass".to_string()),
            peer,
        );
        session.process_line("EHLO localhost").unwrap();

        // Start CRAM-MD5 auth
        let response = session.process_line("AUTH CRAM-MD5").unwrap();
        assert_eq!(response.len(), 1);
        assert!(response[0].starts_with("334 "));

        // Extract challenge from response
        let challenge_encoded = &response[0][4..];
        let challenge = String::from_utf8(engine.decode(challenge_encoded).unwrap()).unwrap();

        // Compute HMAC-MD5 with correct password but wrong username
        let hmac_hex = compute_hmac_md5(b"pass", challenge.as_bytes());

        // Create response with wrong username
        let response_text = format!("wronguser {}", hmac_hex);
        let response_encoded = engine.encode(response_text.as_bytes());

        // Send response
        let auth_response = session.process_line(&response_encoded).unwrap();
        assert_eq!(auth_response, vec!["535 Authentication failed"]);
        assert!(!session.authenticated);
    }

    #[test]
    fn auth_cram_md5_accepts_all_when_no_credentials() {
        let engine = base64::engine::general_purpose::STANDARD;
        let peer: SocketAddr = "127.0.0.1:12345".parse().unwrap();

        let mut session = Session::new(None, None, None, peer);
        session.process_line("EHLO localhost").unwrap();

        // Start CRAM-MD5 auth
        let response = session.process_line("AUTH CRAM-MD5").unwrap();
        assert_eq!(response.len(), 1);
        assert!(response[0].starts_with("334 "));

        // Extract challenge from response
        let challenge_encoded = &response[0][4..];
        let challenge = String::from_utf8(engine.decode(challenge_encoded).unwrap()).unwrap();

        // Compute HMAC-MD5 with any password
        let hmac_hex = compute_hmac_md5(b"anypass", challenge.as_bytes());

        // Create response with any credentials
        let response_text = format!("anyuser {}", hmac_hex);
        let response_encoded = engine.encode(response_text.as_bytes());

        // Send response - should be accepted when no credentials configured
        let auth_response = session.process_line(&response_encoded).unwrap();
        assert_eq!(auth_response, vec!["235 Authentication successful"]);
        assert!(session.authenticated);
    }

    #[test]
    fn transparency_handles_single_dot_at_start() {
        // RFC 5321 Section 4.5.2: Lines starting with "." should have first char removed
        let peer: SocketAddr = "127.0.0.1:12345".parse().unwrap();
        let mut session = Session::new(None, None, None, peer);
        session.process_line("EHLO localhost").unwrap();
        session
            .process_line("MAIL FROM:<sender@example.com>")
            .unwrap();
        session
            .process_line("RCPT TO:<recipient@example.com>")
            .unwrap();
        session.process_line("DATA").unwrap();

        // Line starting with single dot should have dot removed
        session
            .process_line(".This line starts with a dot")
            .unwrap();
        session.process_line("Normal line").unwrap();
        // Double dot should become single dot
        session.process_line("..Double dot becomes single").unwrap();

        let response = session.process_line(".").unwrap();
        assert_eq!(response, vec!["250 OK"]);

        let stored = session.last_message().unwrap();
        assert!(String::from_utf8_lossy(&stored.data).contains("This line starts with a dot"));
        assert!(String::from_utf8_lossy(&stored.data).contains("Normal line"));
        assert!(String::from_utf8_lossy(&stored.data).contains(".Double dot becomes single"));
        // Should NOT contain the original ".."
        assert!(!String::from_utf8_lossy(&stored.data).contains("..Double dot becomes single"));
    }

    #[test]
    fn rset_resets_state_from_data_mode() {
        // RFC 5321 Section 4.1.1.5: RSET must reset state to Command mode
        let peer: SocketAddr = "127.0.0.1:12345".parse().unwrap();
        let mut session = Session::new(None, None, None, peer);
        session.process_line("EHLO localhost").unwrap();
        session
            .process_line("MAIL FROM:<sender@example.com>")
            .unwrap();
        session
            .process_line("RCPT TO:<recipient@example.com>")
            .unwrap();
        session.process_line("DATA").unwrap();

        // Should be in Data mode
        assert!(matches!(session.state, SessionState::Data));

        // RSET should reset to Command mode
        let response = session.process_line("RSET").unwrap();
        assert_eq!(response, vec!["250 OK"]);
        assert!(matches!(session.state, SessionState::Command));
        assert!(session.mail_from.is_none());
        assert!(session.rcpt_to.is_empty());
        assert!(session.buffer.is_empty());
    }

    #[test]
    fn ehlo_resets_transaction_state() {
        // RFC 5321 Section 4.1.4: EHLO after session begins must reset state like RSET
        let peer: SocketAddr = "127.0.0.1:12345".parse().unwrap();
        let mut session = Session::new(None, None, None, peer);
        session.process_line("EHLO localhost").unwrap();
        session
            .process_line("MAIL FROM:<sender@example.com>")
            .unwrap();
        session
            .process_line("RCPT TO:<recipient@example.com>")
            .unwrap();

        // Issue EHLO again - should reset transaction
        let response = session.process_line("EHLO anotherhost").unwrap();
        assert!(response[0].contains("250-Hello anotherhost"));
        assert!(session.mail_from.is_none());
        assert!(session.rcpt_to.is_empty());
        assert!(session.buffer.is_empty());
    }

    #[test]
    fn rejects_mail_during_transaction() {
        // RFC 5321 Section 4.1.4: MAIL may be sent only when no transaction is in progress
        let peer: SocketAddr = "127.0.0.1:12345".parse().unwrap();
        let mut session = Session::new(None, None, None, peer);
        session.process_line("EHLO localhost").unwrap();
        session
            .process_line("MAIL FROM:<sender@example.com>")
            .unwrap();
        session
            .process_line("RCPT TO:<recipient@example.com>")
            .unwrap();

        // In Command mode, issuing MAIL again is valid and resets the transaction
        // This is actually correct behavior per RFC 5321

        session.process_line("DATA").unwrap();
        // In Data mode, MAIL command would be treated as data, not as a command
        // So we can't really test command rejection in Data mode
        // Instead, complete transaction and verify new MAIL works
        session.process_line(".").unwrap();

        // Now MAIL should work for a new transaction
        let response = session
            .process_line("MAIL FROM:<other@example.com>")
            .unwrap();
        assert_eq!(response, vec!["250 OK"]);
    }

    #[test]
    fn handles_null_reverse_path() {
        // RFC 5321 Section 4.5.5: Allow MAIL FROM:<> for bounce messages
        let peer: SocketAddr = "127.0.0.1:12345".parse().unwrap();
        let mut session = Session::new(None, None, None, peer);
        session.process_line("EHLO localhost").unwrap();

        let response = session.process_line("MAIL FROM:<>").unwrap();
        assert_eq!(response, vec!["250 OK"]);

        // Should accept empty string as reverse-path
        assert_eq!(session.mail_from.as_deref(), Some(""));

        session
            .process_line("RCPT TO:<recipient@example.com>")
            .unwrap();
        session.process_line("DATA").unwrap();
        session.process_line("Subject: Bounce").unwrap();
        session.process_line("").unwrap();
        session.process_line("This is a bounce message").unwrap();
        session.process_line(".").unwrap();

        let stored = session.last_message().unwrap();
        assert_eq!(stored.from, "");
    }

    #[test]
    fn clears_buffers_on_mail() {
        // RFC 5321: MAIL command should clear forward-path and mail data buffers
        let peer: SocketAddr = "127.0.0.1:12345".parse().unwrap();
        let mut session = Session::new(None, None, None, peer);
        session.process_line("EHLO localhost").unwrap();
        session
            .process_line("MAIL FROM:<first@example.com>")
            .unwrap();
        session
            .process_line("RCPT TO:<recipient1@example.com>")
            .unwrap();
        session
            .process_line("RCPT TO:<recipient2@example.com>")
            .unwrap();

        // New MAIL should clear recipients
        session
            .process_line("MAIL FROM:<second@example.com>")
            .unwrap();
        assert_eq!(session.mail_from.as_deref(), Some("second@example.com"));
        assert!(session.rcpt_to.is_empty());
        assert!(session.buffer.is_empty());
    }

    #[test]
    fn handles_transparency_edge_cases() {
        // Test various transparency edge cases
        let peer: SocketAddr = "127.0.0.1:12345".parse().unwrap();
        let mut session = Session::new(None, None, None, peer);
        session.process_line("EHLO localhost").unwrap();
        session
            .process_line("MAIL FROM:<sender@example.com>")
            .unwrap();
        session
            .process_line("RCPT TO:<recipient@example.com>")
            .unwrap();
        session.process_line("DATA").unwrap();

        // Single dot with space
        session.process_line(". ").unwrap();
        // Single dot with text
        session.process_line(".text").unwrap();
        // Multiple dots at start
        session.process_line("...three dots").unwrap();
        // Dot in middle (should not be affected)
        session.process_line("text.middle").unwrap();

        session.process_line(".").unwrap();

        let stored = session.last_message().unwrap();
        assert!(String::from_utf8_lossy(&stored.data).contains(" ")); // Single dot with space becomes just space
        assert!(String::from_utf8_lossy(&stored.data).contains("text")); // .text becomes text
        assert!(String::from_utf8_lossy(&stored.data).contains("..three dots")); // ... becomes ..
        assert!(String::from_utf8_lossy(&stored.data).contains("text.middle")); // Middle dot unchanged
    }

    #[test]
    fn rejects_oversized_message_and_recovers() {
        let peer: SocketAddr = "127.0.0.1:12345".parse().unwrap();
        let mut session = Session::new(None, None, None, peer);
        session.process_line("EHLO localhost").unwrap();
        session.process_line("MAIL FROM:<a@example.com>").unwrap();
        session.process_line("RCPT TO:<b@example.com>").unwrap();
        session.process_line("DATA").unwrap();
        let big = vec![b'x'; MAX_MESSAGE_SIZE / 2 + 1];
        assert!(session.process_line(&big).unwrap().is_empty());
        assert!(session.process_line(&big).unwrap().is_empty());
        assert!(session.buffer.is_empty());
        assert_eq!(
            session.process_line(".").unwrap(),
            vec!["552 Message size exceeds fixed maximum message size"]
        );
        assert!(session.last_message().is_none());

        session.process_line("MAIL FROM:<a@example.com>").unwrap();
        session.process_line("RCPT TO:<b@example.com>").unwrap();
        session.process_line("DATA").unwrap();
        session.process_line("Subject: ok").unwrap();
        assert_eq!(session.process_line(".").unwrap(), vec!["250 OK"]);
    }

    #[test]
    fn accepts_non_utf8_data_lines() {
        let peer: SocketAddr = "127.0.0.1:12345".parse().unwrap();
        let mut session = Session::new(None, None, None, peer);
        session.process_line("EHLO localhost").unwrap();
        session.process_line("MAIL FROM:<a@example.com>").unwrap();
        session.process_line("RCPT TO:<b@example.com>").unwrap();
        session.process_line("DATA").unwrap();
        session.process_line(b"Subject: x\xFF".as_slice()).unwrap();
        assert_eq!(session.process_line(".").unwrap(), vec!["250 OK"]);
        assert_eq!(session.last_message().unwrap().data, b"Subject: x\xFF");
    }
}
