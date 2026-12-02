mod parser;
mod server;

pub use parser::{Email, EmailAttachment, RawEmail};
pub use server::{Result, SmtpError, SmtpServer};
