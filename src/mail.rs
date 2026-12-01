//! Mail over SMTP, which is how Scaleway Transactional Email takes it.
//!
//! The framework sends mail through Resend, SES or its log. Brewless gives an application with
//! Transactional Email the variables a Laravel PHP application reads: `MAIL_MAILER=smtp`,
//! `MAIL_HOST=smtp.tem.scaleway.com`, `MAIL_PORT=587`, `MAIL_USERNAME` (the project) and
//! `MAIL_PASSWORD` (a secret key). The provider adds a mailer named `smtp` that reads exactly
//! those, so they work unchanged.
//!
//! The connection is encrypted: STARTTLS, or TLS from the first byte on port 465 (or with
//! `MAIL_SCHEME=smtps`). A sign-in is never sent over a connection that is not encrypted. Only a
//! mailer without a sign-in, such as a mail catcher on a developer's machine, may speak plainly,
//! and takes STARTTLS when the server offers it.

use std::fmt;
use std::time::Duration;

use laravel::config::mail::MailerConfig;
use laravel::config::{Config, Env};
use laravel::container::Registrar;
use laravel::mail::{Email, SentMessage, Transport};
use lettre::address::Envelope;
use lettre::transport::smtp::authentication::Credentials;
use lettre::transport::smtp::client::{Certificate, Tls, TlsParameters};
use lettre::{Address, AsyncSmtpTransport, AsyncTransport, Tokio1Executor};

/// The name of the mailer and of its driver: `MAIL_MAILER=smtp`.
pub const MAILER: &str = "smtp";

/// How the connection to the mail server is encrypted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encryption {
    /// TLS from the first byte (port 465, `MAIL_SCHEME=smtps`).
    Tls,
    /// STARTTLS, or no mail is sent (port 587).
    StartTls,
    /// STARTTLS when the server offers it. Only for a mailer without a sign-in.
    WhenOffered,
    /// No encryption (`MAIL_SCHEME=plain`). Only for a mailer without a sign-in.
    None,
}

/// The settings of the `smtp` mailer, read from the variables Laravel reads.
#[derive(Clone, PartialEq, Eq)]
pub struct SmtpSettings {
    /// `MAIL_HOST`.
    pub host: String,
    /// `MAIL_PORT` (587).
    pub port: u16,
    /// `MAIL_USERNAME`.
    pub username: Option<String>,
    /// `MAIL_PASSWORD`.
    pub password: Option<String>,
    /// From `MAIL_SCHEME` (or `MAIL_ENCRYPTION`) and the port.
    pub encryption: Encryption,
    /// `MAIL_CA_FILE`: a PEM file with the certificate authority of a mail server of your own.
    pub ca_file: Option<String>,
    /// `MAIL_TIMEOUT` (30): seconds one step of the conversation may take.
    pub timeout: u64,
}

/// The password stays out of logs and panics.
impl fmt::Debug for SmtpSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SmtpSettings")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "set"))
            .field("encryption", &self.encryption)
            .field("ca_file", &self.ca_file)
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl SmtpSettings {
    /// Read the settings; `None` without `MAIL_HOST`.
    #[must_use]
    pub fn from_env(env: &Env) -> Option<Self> {
        let text = |key: &str| env.get::<String>(key).filter(|value| !value.trim().is_empty());

        let host = text("MAIL_HOST")?;
        let port = text("MAIL_PORT")
            .and_then(|port| port.trim().parse().ok())
            .unwrap_or(587);
        let username = text("MAIL_USERNAME");
        let password = text("MAIL_PASSWORD");
        let signs_in = username.is_some() && password.is_some();
        let scheme = text("MAIL_SCHEME").or_else(|| text("MAIL_ENCRYPTION"));

        Some(Self {
            encryption: encryption(scheme.as_deref(), port, signs_in),
            host: host.trim().to_owned(),
            port,
            username,
            password,
            ca_file: text("MAIL_CA_FILE"),
            timeout: text("MAIL_TIMEOUT")
                .and_then(|seconds| seconds.trim().parse().ok())
                .unwrap_or(30),
        })
    }
}

/// What the scheme and the port ask for. With a sign-in the answer is never less than STARTTLS.
#[must_use]
pub fn encryption(scheme: Option<&str>, port: u16, signs_in: bool) -> Encryption {
    let scheme = scheme.map(|scheme| scheme.trim().to_ascii_lowercase());

    match scheme.as_deref() {
        Some("smtps" | "ssl") => Encryption::Tls,
        Some("tls" | "starttls") => Encryption::StartTls,
        _ if port == 465 => Encryption::Tls,
        _ if signs_in => Encryption::StartTls,
        Some("plain" | "none") => Encryption::None,
        _ => Encryption::WhenOffered,
    }
}

/// Add the `smtp` mailer when the container was given a mail server and the application has no
/// mailer of that name itself.
pub fn configure(config: &mut Config, env: &Env) {
    if config.mail.mailers.contains_key(MAILER) {
        return;
    }

    if let Some(settings) = SmtpSettings::from_env(env) {
        config
            .mail
            .add_mailer(MAILER, MailerConfig::custom(MAILER).settings(settings));
    }
}

/// Register the driver the `smtp` mailer uses.
pub fn register(app: &mut Registrar) {
    app.mail().extend(MAILER, async |_app, mailer| {
        SmtpTransport::new(mailer.settings::<SmtpSettings>()?)
    });
}

/// Sends an email to an SMTP server.
pub struct SmtpTransport {
    mailer: AsyncSmtpTransport<Tokio1Executor>,
}

impl fmt::Debug for SmtpTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SmtpTransport").finish_non_exhaustive()
    }
}

impl SmtpTransport {
    /// A transport for these settings. Nothing is connected until the first email.
    ///
    /// # Errors
    ///
    /// Fails when the certificate authority cannot be read, or the host is not a name TLS can check.
    pub fn new(settings: &SmtpSettings) -> laravel::Result<Self> {
        let parameters = || -> laravel::Result<TlsParameters> {
            let mut builder = TlsParameters::builder(settings.host.clone());

            if let Some(file) = &settings.ca_file {
                let pem =
                    std::fs::read(file).map_err(|error| failed(format!("MAIL_CA_FILE cannot be read: {error}")))?;
                builder = builder.add_root_certificate(Certificate::from_pem(&pem).map_err(failed)?);
            }

            builder.build_rustls().map_err(failed)
        };

        let tls = match settings.encryption {
            Encryption::Tls => Tls::Wrapper(parameters()?),
            Encryption::StartTls => Tls::Required(parameters()?),
            Encryption::WhenOffered => Tls::Opportunistic(parameters()?),
            Encryption::None => Tls::None,
        };

        let mut builder = AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(settings.host.as_str())
            .port(settings.port)
            .tls(tls)
            .timeout(Some(Duration::from_secs(settings.timeout.max(1))));

        if let (Some(username), Some(password)) = (&settings.username, &settings.password) {
            builder = builder.credentials(Credentials::new(username.clone(), password.clone()));
        }

        Ok(Self {
            mailer: builder.build(),
        })
    }
}

impl Transport for SmtpTransport {
    async fn send(&self, email: &Email) -> laravel::Result<SentMessage> {
        let address = |address: &laravel::mail::Address| address.email().parse::<Address>().map_err(failed);

        let recipients = email
            .to()
            .iter()
            .chain(email.cc())
            .chain(email.bcc())
            .map(address)
            .collect::<laravel::Result<Vec<_>>>()?;
        let envelope = Envelope::new(Some(address(email.from())?), recipients).map_err(failed)?;
        let message = email.to_mime().await?;

        let response = self.mailer.send_raw(&envelope, &message).await.map_err(failed)?;

        // "250 2.0.0 Ok: queued as <id>": the server's own name for the message, when it gives one.
        Ok(response
            .message()
            .find_map(queued_as)
            .map_or_else(SentMessage::default, SentMessage::new))
    }
}

/// The id in a server's `queued as <id>`.
fn queued_as(line: &str) -> Option<String> {
    let lower = line.to_ascii_lowercase();
    let id = line[lower.find("queued as ")? + "queued as ".len()..]
        .split_whitespace()
        .next()?
        .trim_matches(|character: char| !character.is_ascii_alphanumeric() && character != '-' && character != '_');

    (!id.is_empty()).then(|| id.to_owned())
}

fn failed(error: impl fmt::Display) -> laravel::Error {
    laravel::Error::new(500, SmtpFailed(error.to_string()))
}

#[derive(Debug)]
struct SmtpFailed(String);

impl fmt::Display for SmtpFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "brewless: mail over SMTP failed: {}", self.0)
    }
}

impl std::error::Error for SmtpFailed {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_variables_of_transactional_email_are_read_unchanged() {
        let settings = SmtpSettings::from_env(&Env::from_iter([
            ("MAIL_MAILER", "smtp"),
            ("MAIL_HOST", "smtp.tem.scaleway.com"),
            ("MAIL_PORT", "587"),
            ("MAIL_USERNAME", "project-id"),
            ("MAIL_PASSWORD", "secret-key"),
        ]))
        .unwrap();

        assert_eq!(settings.host, "smtp.tem.scaleway.com");
        assert_eq!(settings.port, 587);
        assert_eq!(settings.encryption, Encryption::StartTls);
        assert_eq!(settings.username.as_deref(), Some("project-id"));
        assert!(!format!("{settings:?}").contains("secret-key"));
    }

    #[test]
    fn without_a_host_there_is_no_mailer() {
        assert_eq!(SmtpSettings::from_env(&Env::from_iter([("MAIL_PORT", "587")])), None);
    }

    #[test]
    fn a_sign_in_is_never_sent_in_the_clear() {
        assert_eq!(encryption(None, 587, true), Encryption::StartTls);
        assert_eq!(encryption(None, 25, true), Encryption::StartTls);
        assert_eq!(encryption(Some("plain"), 25, true), Encryption::StartTls);
        assert_eq!(encryption(Some("none"), 1025, true), Encryption::StartTls);
        assert_eq!(encryption(None, 465, true), Encryption::Tls);
        assert_eq!(encryption(Some("smtps"), 2465, true), Encryption::Tls);
        assert_eq!(encryption(Some("SSL"), 587, false), Encryption::Tls);
    }

    #[test]
    fn a_mailer_without_a_sign_in_takes_what_the_server_offers() {
        assert_eq!(encryption(None, 1025, false), Encryption::WhenOffered);
        assert_eq!(encryption(Some("smtp"), 25, false), Encryption::WhenOffered);
        assert_eq!(encryption(Some("plain"), 1025, false), Encryption::None);
        assert_eq!(encryption(Some("tls"), 1025, false), Encryption::StartTls);
    }

    #[test]
    fn the_servers_own_name_for_the_message_is_kept() {
        assert_eq!(
            queued_as("2.0.0 Ok: queued as 4b2f9c1e-77aa").as_deref(),
            Some("4b2f9c1e-77aa")
        );
        assert_eq!(queued_as("Ok: Queued as <ABC123>").as_deref(), Some("ABC123"));
        assert_eq!(queued_as("2.0.0 Ok"), None);
    }

    #[test]
    fn the_mailer_is_added_only_with_a_host_and_never_over_the_applications_own() {
        let env = Env::from_iter([("MAIL_MAILER", "smtp"), ("MAIL_HOST", "mail.example.test")]);
        let mut config = Config::from_env(&env);
        configure(&mut config, &env);
        assert!(
            matches!(config.mail.mailers.get(MAILER), Some(MailerConfig::Custom(mailer)) if mailer.driver == MAILER)
        );

        let none = Env::from_iter([("MAIL_MAILER", "log")]);
        let mut config = Config::from_env(&none);
        configure(&mut config, &none);
        assert!(!config.mail.mailers.contains_key(MAILER));
    }
}
