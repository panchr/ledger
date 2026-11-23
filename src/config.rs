//! `.ledger/config.yaml`: settings for one project, committed along with it.
//!
//! Today it says where the issues live. With no config file, or no `store`
//! in it, they're Markdown files in `.ledger/issues`. To keep them in S3, or
//! any service that speaks its API:
//!
//! ```yaml
//! store: s3://my-bucket/issues/web-app
//! endpoint: https://<account>.r2.cloudflarestorage.com   # only for S3-compatible services
//! region: auto
//! ```
//!
//! Credentials never go here: they come from the environment or your AWS
//! profile (see `s3::Credentials::find`).

use std::fs;
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

pub const CONFIG_FILE: &str = "config.yaml";

#[derive(Debug, Default, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Config {
    /// Where issues are kept: an `s3://bucket/prefix` URL. Leave it out to
    /// keep them in `.ledger/issues`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<String>,
    /// The URL of an S3-compatible service, like
    /// `https://<account>.r2.cloudflarestorage.com`. Leave it out for AWS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// The bucket's region. Defaults to `AWS_REGION`, your AWS profile's
    /// region, or `us-east-1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// Put the bucket in the URL path instead of the host name. On by
    /// default with a custom endpoint, off for AWS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_style: Option<bool>,
    /// The AWS profile to take credentials from, instead of `AWS_PROFILE`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
}

impl Config {
    /// Read `config.yaml` from a `.ledger` folder. A missing file is an empty
    /// config.
    pub fn load(ledger_dir: &Path) -> Result<Config> {
        let path = ledger_dir.join(CONFIG_FILE);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Config::default()),
            Err(e) => return Err(e).with_context(|| format!("couldn't read {}", path.display())),
        };
        if text.trim().is_empty() {
            return Ok(Config::default());
        }
        let config: Config = serde_yaml_ng::from_str(&text).map_err(|e| {
            anyhow!(
                "{} isn't a valid ledger config: {e}\n\
                 hint: the settings are store, endpoint, region, path-style and profile",
                path.display()
            )
        })?;
        if let Some(store) = &config.store {
            S3Url::parse(store).with_context(|| format!("in {}", path.display()))?;
        }
        Ok(config)
    }

    /// Write `config.yaml`, with a comment saying what it's for.
    pub fn save(&self, ledger_dir: &Path) -> Result<()> {
        let path = ledger_dir.join(CONFIG_FILE);
        let yaml = serde_yaml_ng::to_string(self)?;
        let text = format!(
            "# Settings for this project's issues. Commit this file, so everyone working\n\
             # here uses the same store. Credentials come from your environment, not here.\n{yaml}"
        );
        let tmp = ledger_dir.join(format!(".{CONFIG_FILE}.tmp-{}", std::process::id()));
        fs::write(&tmp, text).with_context(|| format!("couldn't write {}", tmp.display()))?;
        fs::rename(&tmp, &path).with_context(|| format!("couldn't save {}", path.display()))?;
        Ok(())
    }
}

/// An `s3://bucket/prefix` URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S3Url {
    pub bucket: String,
    /// Empty, or ending in `/`.
    pub prefix: String,
}

impl S3Url {
    pub fn parse(url: &str) -> Result<S3Url> {
        let hint = "hint: it should look like s3://my-bucket or s3://my-bucket/some/prefix";
        let Some(rest) = url.trim().strip_prefix("s3://") else {
            bail!("the store should be an S3 URL, but it's '{url}'\n{hint}");
        };
        let (bucket, prefix) = rest.split_once('/').unwrap_or((rest, ""));
        let valid_bucket = (3..=63).contains(&bucket.len())
            && bucket.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
            && !bucket.starts_with(['.', '-'])
            && !bucket.ends_with(['.', '-']);
        if !valid_bucket {
            bail!(
                "'{bucket}' isn't a valid bucket name in {url}\n\
                 hint: bucket names are 3 to 63 lowercase letters, digits, dots and hyphens"
            );
        }
        let prefix = prefix.trim_matches('/');
        if prefix.split('/').any(|part| part == "." || part == "..") || prefix.contains("//") {
            bail!("the prefix in {url} has an empty, '.' or '..' part\n{hint}");
        }
        let prefix = if prefix.is_empty() { String::new() } else { format!("{prefix}/") };
        Ok(S3Url { bucket: bucket.to_string(), prefix })
    }
}

impl std::fmt::Display for S3Url {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "s3://{}/{}", self.bucket, self.prefix.trim_end_matches('/'))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_s3_urls() {
        let url = S3Url::parse("s3://my-bucket/teams/web/").unwrap();
        assert_eq!((url.bucket.as_str(), url.prefix.as_str()), ("my-bucket", "teams/web/"));
        assert_eq!(url.to_string(), "s3://my-bucket/teams/web");
        let bare = S3Url::parse("s3://my-bucket").unwrap();
        assert_eq!(bare.prefix, "");
        assert!(S3Url::parse("https://my-bucket/x").is_err());
        assert!(S3Url::parse("s3://My_Bucket/x").is_err());
        assert!(S3Url::parse("s3://ok-bucket/a/../b").is_err());
        assert!(S3Url::parse("s3://ok-bucket/a//b").is_err());
    }

    #[test]
    fn loads_and_saves() {
        let dir = tempfile::TempDir::new().unwrap();
        assert_eq!(Config::load(dir.path()).unwrap(), Config::default());
        let config = Config {
            store: Some("s3://bucket-one/p".into()),
            endpoint: Some("http://localhost:9000".into()),
            path_style: Some(true),
            ..Config::default()
        };
        config.save(dir.path()).unwrap();
        let text = fs::read_to_string(dir.path().join(CONFIG_FILE)).unwrap();
        assert!(text.contains("store: s3://bucket-one/p\nendpoint: http://localhost:9000\npath-style: true\n"));
        assert_eq!(Config::load(dir.path()).unwrap(), config);

        fs::write(dir.path().join(CONFIG_FILE), "stor: s3://bucket-one\n").unwrap();
        let err = format!("{:#}", Config::load(dir.path()).unwrap_err());
        assert!(err.contains("unknown field `stor`"), "{err}");
        fs::write(dir.path().join(CONFIG_FILE), "store: /tmp/issues\n").unwrap();
        assert!(format!("{:#}", Config::load(dir.path()).unwrap_err()).contains("should be an S3 URL"));
    }
}
