//! SMTP delivery, replacing `nodemailer` (`utils/mails/mailer.ts`).

use lettre::message::{MultiPart, SinglePart, header};
use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use serde_json::{Value, json};

#[derive(Debug, thiserror::Error)]
pub enum MailError {
    #[error("No smtp configuration found")]
    NotConfigured,
    #[error("invalid mail address: {0}")]
    Address(String),
    #[error("failed to build message: {0}")]
    Build(String),
    #[error("smtp error: {0}")]
    Transport(String),
}

struct Smtp {
    host: String,
    port: u16,
    username: String,
    password: String,
}

fn read_settings(settings: &Value) -> Result<Smtp, MailError> {
    let host = settings
        .get("host")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or(MailError::NotConfigured)?
        .to_string();

    // The stored value may be a number or a string depending on who wrote it.
    let port = settings
        .get("port")
        .and_then(|value| {
            value
                .as_u64()
                .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
        })
        .unwrap_or(587) as u16;

    Ok(Smtp {
        host,
        port,
        username: settings
            .get("username")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        password: settings
            .get("password")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    })
}

/// Sends a message and returns a delivery summary.
///
/// The original returned the caught error *as the response payload* with a
/// null `error` field and HTTP 200, so a failed send looked like a successful
/// one. Failures propagate here.
pub async fn send_email(
    settings: &Value,
    to: &str,
    subject: &str,
    text: &str,
    html: &str,
) -> Result<Value, MailError> {
    let smtp = read_settings(settings)?;

    // `from: "${username}" <${username}>` -- the original used the SMTP
    // username as both display name and address.
    let from = format!("{} <{}>", smtp.username, smtp.username);

    let builder = Message::builder()
        .from(from.parse().map_err(|err| MailError::Address(format!("{err}")))?)
        .to(to.parse().map_err(|err| MailError::Address(format!("{err}")))?)
        .subject(subject);

    let message = if html.is_empty() {
        builder
            .singlepart(SinglePart::builder().header(header::ContentType::TEXT_PLAIN).body(text.to_string()))
            .map_err(|err| MailError::Build(err.to_string()))?
    } else if text.is_empty() {
        builder
            .singlepart(SinglePart::builder().header(header::ContentType::TEXT_HTML).body(html.to_string()))
            .map_err(|err| MailError::Build(err.to_string()))?
    } else {
        builder
            .multipart(MultiPart::alternative_plain_html(text.to_string(), html.to_string()))
            .map_err(|err| MailError::Build(err.to_string()))?
    };

    // `secure: false` in nodemailer means "connect in the clear, then upgrade
    // via STARTTLS if the server offers it". `starttls_relay` requires the
    // upgrade, which is the safe reading of that intent.
    let transport = AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&smtp.host)
        .map_err(|err| MailError::Transport(err.to_string()))?
        .port(smtp.port)
        .credentials(Credentials::new(smtp.username.clone(), smtp.password.clone()))
        .build();

    let response = transport
        .send(message)
        .await
        .map_err(|err| MailError::Transport(err.to_string()))?;

    Ok(json!({
        "accepted": [to],
        "rejected": [],
        "response": response.code().to_string(),
        "messageId": response.message().collect::<Vec<_>>().join(" "),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_configuration_is_rejected() {
        assert!(matches!(read_settings(&json!({})), Err(MailError::NotConfigured)));
        assert!(matches!(
            read_settings(&json!({ "host": "" })),
            Err(MailError::NotConfigured)
        ));
    }

    #[test]
    fn port_accepts_numbers_and_strings() {
        let numeric = read_settings(&json!({ "host": "mail", "port": 2525 })).unwrap();
        assert_eq!(numeric.port, 2525);

        let textual = read_settings(&json!({ "host": "mail", "port": "465" })).unwrap();
        assert_eq!(textual.port, 465);

        let missing = read_settings(&json!({ "host": "mail" })).unwrap();
        assert_eq!(missing.port, 587);
    }
}
