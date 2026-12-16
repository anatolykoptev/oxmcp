use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use reqwest::StatusCode;
use serde_json::Value;
use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::catalog_cache::{Digest, DigestKey};
use crate::helper_process;

const HELPER_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_LIFETIME: Duration = Duration::from_secs(300);
const EXPIRY_MARGIN: Duration = Duration::from_secs(10);
const MAX_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);

pub(crate) enum Auth<'a> {
    Static(&'a str),
    #[cfg(unix)]
    File(crate::token::TokenFile),
    Command(TokenCommand),
}

impl Auth<'_> {
    /// The digest of the token a request would carry now. Reads the token file or runs the
    /// helper, so a rotated token shows. Errors name the source, never the value.
    pub(crate) async fn digest(&self, key: &DigestKey) -> Result<Digest> {
        Ok(match self {
            Self::Static(token) => key.digest(token),
            #[cfg(unix)]
            Self::File(file) => key.digest(&file.read()?),
            Self::Command(command) => key.digest(&command.token().await?),
        })
    }
}

/// What a catalog's requests carried and were answered with. The HTTP client fills it in as it
/// sends, so it holds the credential each request actually used and each refusal by its status,
/// whatever the body said.
pub(crate) struct Ledger {
    key: Arc<DigestKey>,
    seen: std::sync::Mutex<Seen>,
}

#[derive(Default)]
struct Seen {
    credential: Carried,
    refused: bool,
}

#[derive(Clone, Copy, Default)]
enum Carried {
    #[default]
    Nothing,
    One(Digest),
    Several,
}

/// How a recorded catalog may be bound to a credential.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Every request carried the token with this digest, and none was refused.
    Bound(Digest),
    /// A request was answered with HTTP 401 or 403.
    Refused,
    /// The requests did not all carry one token, or none carried one.
    Unbound,
}

impl Ledger {
    pub(crate) fn new(key: Arc<DigestKey>) -> Self {
        Self {
            key,
            seen: std::sync::Mutex::default(),
        }
    }

    /// Note one request: the token it carried, if any, and the status it was answered with.
    pub(crate) fn record(&self, token: Option<&str>, status: StatusCode) {
        let mut seen = self.seen.lock().unwrap();
        seen.refused |= matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN);
        seen.credential = match (seen.credential, token.map(|token| self.key.digest(token))) {
            (Carried::Nothing, Some(digest)) => Carried::One(digest),
            (Carried::One(first), Some(digest)) if first == digest => Carried::One(first),
            _ => Carried::Several,
        };
    }

    pub(crate) fn outcome(&self) -> Outcome {
        let seen = self.seen.lock().unwrap();
        match seen.credential {
            _ if seen.refused => Outcome::Refused,
            Carried::One(digest) => Outcome::Bound(digest),
            Carried::Nothing | Carried::Several => Outcome::Unbound,
        }
    }
}

/// A bearer token fetched for every request instead of fixed at connect time.
pub(crate) enum TokenSource {
    #[cfg(unix)]
    File(crate::token::TokenFile),
    Command(TokenCommand),
}

struct Cached {
    token: Arc<str>,
    until: Instant,
}

pub(crate) struct TokenCommand {
    program: PathBuf,
    hidden_env: Arc<[String]>,
    cached: Mutex<Option<Cached>>,
}

impl TokenCommand {
    pub(crate) fn new(program: PathBuf, hidden_env: Arc<[String]>) -> Self {
        Self {
            program,
            hidden_env,
            cached: Mutex::new(None),
        }
    }

    #[cfg(test)]
    pub(crate) fn hidden_env(&self) -> &[String] {
        &self.hidden_env
    }

    pub(crate) async fn token(&self) -> Result<Arc<str>> {
        let mut cached = self.cached.lock().await;
        if let Some(entry) = cached.as_ref()
            && Instant::now() < entry.until
        {
            return Ok(entry.token.clone());
        }
        self.refresh(&mut cached).await
    }

    pub(crate) async fn after_rejection(&self, rejected: &Arc<str>) -> Result<Arc<str>> {
        let mut cached = self.cached.lock().await;
        if let Some(entry) = cached.as_ref()
            && Instant::now() < entry.until
            && !Arc::ptr_eq(&entry.token, rejected)
        {
            // Another request refreshed this generation, even if the helper
            // printed the same token again.
            return Ok(entry.token.clone());
        }
        self.refresh(&mut cached).await
    }

    async fn refresh(&self, cached: &mut Option<Cached>) -> Result<Arc<str>> {
        *cached = None;
        let output = helper_process::run(&self.program, None, &self.hidden_env, HELPER_TIMEOUT)
            .await
            .context("running credential helper")?;
        ensure!(
            output.status.success(),
            "credential helper exited with {}",
            output.status
        );
        let (token, lifetime) = parse(&output.stdout)?;
        let now = Instant::now();
        *cached = Some(Cached {
            token: token.clone(),
            until: now.checked_add(lifetime).unwrap_or(now),
        });
        Ok(token)
    }
}

fn parse(output: &[u8]) -> Result<(Arc<str>, Duration)> {
    let text = std::str::from_utf8(output)
        .context("credential helper output is not UTF-8")?
        .trim();
    let (token, lifetime): (Arc<str>, Duration) = if text.starts_with('{') {
        let value: Value = serde_json::from_str(text)
            .map_err(|_| anyhow::anyhow!("invalid credential helper JSON"))?;
        let token = value
            .get("token")
            .and_then(Value::as_str)
            .context("credential helper JSON has no string \"token\"")?;
        let lifetime = match value.get("expires_in") {
            None | Some(Value::Null) => DEFAULT_LIFETIME,
            Some(seconds) => Duration::from_secs(
                seconds
                    .as_u64()
                    .context("\"expires_in\" must be a whole number of seconds")?,
            )
            .min(MAX_LIFETIME)
            .saturating_sub(EXPIRY_MARGIN),
        };
        (Arc::from(token), lifetime)
    } else {
        (Arc::from(text), DEFAULT_LIFETIME)
    };
    ensure!(
        !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_graphic()),
        "credential helper printed an invalid bearer token"
    );
    Ok((token, lifetime))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::helper_process::python_helper;

    #[test]
    fn token_formats_and_expiry_margin() {
        assert_eq!(
            parse(b"token\n").unwrap(),
            ("token".into(), DEFAULT_LIFETIME)
        );
        for (expiry, lifetime) in [
            (5, Duration::ZERO),
            (70, Duration::from_secs(60)),
            (u64::MAX, MAX_LIFETIME - EXPIRY_MARGIN),
        ] {
            let json = format!(r#"{{"token":"t","expires_in":{expiry}}}"#);
            assert_eq!(parse(json.as_bytes()).unwrap(), ("t".into(), lifetime));
        }
        let error = parse(br#"{"token":"secret value","expires_in":5}"#).unwrap_err();
        assert!(!format!("{error:#}").contains("secret value"));
    }

    #[cfg(unix)]
    #[test]
    fn the_ledger_binds_one_token_and_fails_closed_on_anything_else() {
        let dir = tempfile::tempdir().unwrap();
        let key = Arc::new(DigestKey::open(dir.path()).unwrap());
        let ledger = || Ledger::new(key.clone());

        let fresh = ledger();
        assert_eq!(fresh.outcome(), Outcome::Unbound);
        fresh.record(Some("synthetic-a"), StatusCode::OK);
        fresh.record(Some("synthetic-a"), StatusCode::NOT_FOUND);
        assert_eq!(fresh.outcome(), Outcome::Bound(key.digest("synthetic-a")));
        fresh.record(Some("synthetic-b"), StatusCode::OK);
        assert_eq!(fresh.outcome(), Outcome::Unbound);

        let rotated_back = ledger();
        for token in ["synthetic-a", "synthetic-b", "synthetic-a"] {
            rotated_back.record(Some(token), StatusCode::OK);
        }
        assert_eq!(rotated_back.outcome(), Outcome::Unbound);

        let anonymous = ledger();
        anonymous.record(Some("synthetic-a"), StatusCode::OK);
        anonymous.record(None, StatusCode::OK);
        assert_eq!(anonymous.outcome(), Outcome::Unbound);

        for status in [StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN] {
            let refused = ledger();
            refused.record(Some("synthetic-a"), status);
            refused.record(Some("synthetic-a"), StatusCode::OK);
            assert_eq!(refused.outcome(), Outcome::Refused, "{status}");
        }
    }

    #[tokio::test]
    async fn concurrent_rejections_share_the_same_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let command = TokenCommand::new(
            python_helper(dir.path(), "print('same-token')\n"),
            Arc::default(),
        );
        let (first, other) = tokio::join!(command.token(), command.token());
        let first = first.unwrap();
        assert!(Arc::ptr_eq(&first, &other.unwrap()));
        let (renewed, other) = tokio::join!(
            command.after_rejection(&first),
            command.after_rejection(&first),
        );
        let renewed = renewed.unwrap();
        assert!(!Arc::ptr_eq(&first, &renewed));
        assert!(Arc::ptr_eq(&renewed, &other.unwrap()));
    }

    #[tokio::test]
    async fn rejection_refreshes_an_expired_newer_generation() {
        let dir = tempfile::tempdir().unwrap();
        let command = TokenCommand::new(
            python_helper(dir.path(), "print('same-token')\n"),
            Arc::default(),
        );
        let rejected = command.token().await.unwrap();
        let newer = command.after_rejection(&rejected).await.unwrap();
        assert!(!Arc::ptr_eq(&rejected, &newer));

        tokio::time::pause();
        tokio::time::advance(DEFAULT_LIFETIME).await;
        tokio::time::resume();
        let refreshed = command.after_rejection(&rejected).await.unwrap();
        assert!(!Arc::ptr_eq(&newer, &refreshed));
    }

    #[tokio::test]
    async fn helper_timeout_and_exit_failure_report_no_output() {
        let dir = tempfile::tempdir().unwrap();
        let failing = TokenCommand::new(
            python_helper(
                dir.path(),
                "import sys\nprint('secret-out')\nprint('secret-err', file=sys.stderr)\nsys.exit(9)\n",
            ),
            Arc::default(),
        );
        let error = format!("{:#}", failing.token().await.unwrap_err());
        assert!(error.contains("credential helper exited with"), "{error}");
        assert!(!error.contains("secret"), "{error}");

        let slow_dir = tempfile::tempdir().unwrap();
        let slow = python_helper(slow_dir.path(), "import time\ntime.sleep(30)\n");
        let error = helper_process::run(&slow, None, &[], Duration::from_millis(100))
            .await
            .err()
            .unwrap();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    }
}
