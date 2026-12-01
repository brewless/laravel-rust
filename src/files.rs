//! A file everybody may read, at the files address.
//!
//! Brewless puts a files address at the edge in front of the application's bucket and gives it
//! to the application as `AWS_URL`, so `Disk::url()` names it. The edge asks the bucket without
//! a key: only a file stored as public is served there, every other file answers `403`.
//!
//! The framework's `s3` disk sends no ACL with what it writes (`laravel-rust` 0.1.2 and 0.1.3:
//! "the bucket's policy decides who may download its files"), so every file it writes is
//! private, where Laravel for PHP has `Storage::put($path, $contents, 'public')`. Until the
//! framework has such an option, a file is made public after it was written:
//!
//! ```no_run
//! # async fn example() -> laravel::Result<()> {
//! let disk = laravel::storage::default_disk()?;
//! disk.put("avatars/1.png", vec![0_u8]).await?;
//! brewless_laravel::files::make_public("avatars/1.png").await?;
//! let url = disk.url("avatars/1.png").await?; // https://cdn.example.eu/avatars/1.png
//! # Ok(()) }
//! ```
//!
//! The file is private for the moment between the two calls, never public by accident. The edge
//! keeps a public file as long as the `Cache-Control` the bucket sends with it says, and a file
//! without one for a day: a file that is written again under the same name is served as it was
//! until then, so give a file that changes a new name.

use aws_config::{BehaviorVersion, Region};
use aws_sdk_s3::Client;
use aws_sdk_s3::config::Credentials;
use aws_sdk_s3::types::ObjectCannedAcl;
use aws_smithy_http_client::tls::{Provider, rustls_provider::CryptoMode};
use laravel::config::filesystems::{DiskConfig, S3Disk};

/// Let everybody read a file on the application's default disk.
///
/// # Errors
///
/// Fails when the default disk is not an `s3` disk, and when the bucket refuses.
pub async fn make_public(path: &str) -> laravel::Result<()> {
    let disk = laravel::config().filesystems.default.clone();

    acl(&disk, path, ObjectCannedAcl::PublicRead).await
}

/// Let nobody but the application read the file again.
///
/// # Errors
///
/// As [`make_public`].
pub async fn make_private(path: &str) -> laravel::Result<()> {
    let disk = laravel::config().filesystems.default.clone();

    acl(&disk, path, ObjectCannedAcl::Private).await
}

/// Let everybody read a file on the disk of this name.
///
/// # Errors
///
/// As [`make_public`].
pub async fn make_public_on(disk: &str, path: &str) -> laravel::Result<()> {
    acl(disk, path, ObjectCannedAcl::PublicRead).await
}

async fn acl(disk: &str, path: &str, acl: ObjectCannedAcl) -> laravel::Result<()> {
    let config = laravel::config();
    let Some(DiskConfig::S3(settings)) = config.filesystems.disks.get(disk) else {
        return Err(problem(format!("the disk `{disk}` is not an s3 disk")));
    };
    let key = key_of(path).ok_or_else(|| problem("the path of the file is not one inside the disk".to_owned()))?;

    client(settings)
        .await
        .put_object_acl()
        .bucket(&settings.bucket)
        .key(key)
        .acl(acl)
        .send()
        .await
        .map_err(|error| {
            problem(format!(
                "the bucket did not change who may read the file: {}",
                aws_sdk_s3::error::DisplayErrorContext(&error)
            ))
        })?;

    Ok(())
}

/// The name of the file in the bucket: the path without a leading slash. Not a path that leaves
/// the disk, as the framework refuses one too.
fn key_of(path: &str) -> Option<&str> {
    let key = path.trim_start_matches('/');
    let inside = !key.is_empty() && !key.contains('\\') && key.split('/').all(|part| part != ".." && part != ".");

    inside.then_some(key)
}

/// A client for the disk's bucket, set up as the framework sets its own up.
async fn client(disk: &S3Disk) -> Client {
    let mut loader = aws_config::defaults(BehaviorVersion::latest())
        .http_client(
            aws_smithy_http_client::Builder::new()
                .tls_provider(Provider::Rustls(CryptoMode::Ring))
                .build_https(),
        )
        .region(Region::new(disk.region.clone()));

    if let Some(key) = &disk.credentials {
        loader = loader.credentials_provider(Credentials::new(
            &key.access_key,
            &key.secret_key,
            key.session_token.clone(),
            None,
            "brewless",
        ));
    }

    let mut builder = aws_sdk_s3::config::Builder::from(&loader.load().await).force_path_style(disk.path_style);

    if let Some(endpoint) = &disk.endpoint {
        builder = builder.endpoint_url(endpoint);
    }

    Client::from_conf(builder.build())
}

fn problem(message: String) -> laravel::Error {
    laravel::Error::new(500, FilesFailed(message))
}

#[derive(Debug)]
struct FilesFailed(String);

impl std::fmt::Display for FilesFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "brewless: {}", self.0)
    }
}

impl std::error::Error for FilesFailed {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_is_named_inside_the_disk() {
        assert_eq!(key_of("avatars/1.png"), Some("avatars/1.png"));
        assert_eq!(key_of("/avatars/1.png"), Some("avatars/1.png"));
        assert_eq!(key_of("../other/1.png"), None);
        assert_eq!(key_of("avatars/../../1.png"), None);
        assert_eq!(key_of("a\\b"), None);
        assert_eq!(key_of(""), None);
    }
}
