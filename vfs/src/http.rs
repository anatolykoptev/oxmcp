// Modified in mcpmount, a project based on openai/mcpfs.
use std::borrow::Cow;
use std::collections::HashMap;
use std::future::ready;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures::StreamExt;
use reqwest::header::{
    ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, RETRY_AFTER,
    WWW_AUTHENTICATE,
};
use reqwest::{RequestBuilder, Response, StatusCode};
use rmcp::model::{
    ClientJsonRpcMessage, ClientRequest, ErrorData, JsonRpcMessage, ServerJsonRpcMessage,
};
use rmcp::transport::common::client_side_sse::{BoxedSseResponse, ExponentialBackoff};
use rmcp::transport::common::http_header::{
    EVENT_STREAM_MIME_TYPE, HEADER_LAST_EVENT_ID, HEADER_SESSION_ID, JSON_MIME_TYPE,
};
use rmcp::transport::streamable_http_client::{
    AuthRequiredError, HttpStatusError, InsufficientScopeError, StreamableHttpClient,
    StreamableHttpError, StreamableHttpPostResponse, StreamableHttpResponseLimits,
};
use sse_stream::SseStream;
use zeroize::Zeroizing;

use crate::catalog_result::{CatalogRequests, RawMessage};
use crate::credential::{Ledger, TokenSource};

// Match the SDK's stdio frame and SSE event limits.
pub(crate) const MAX_BODY: usize = 16 * 1024 * 1024;

type HttpError = StreamableHttpError<reqwest::Error>;
type PostResponse = StreamableHttpPostResponse;

/// The bearer token a request carried. Response-derived diagnostics are scrubbed of it:
/// a server or gateway that reflects the `Authorization` header must not put it into error text.
type Secret = Option<Zeroizing<String>>;

const REDACTED: &str = "[redacted]";

fn redact<'a>(text: &'a str, secret: &Secret) -> Cow<'a, str> {
    match secret {
        Some(secret) if !secret.is_empty() && text.contains(secret.as_str()) => {
            Cow::Owned(text.replace(secret.as_str(), REDACTED))
        }
        _ => Cow::Borrowed(text),
    }
}

/// Scrub errors where HTTP replies enter the SDK. Use the credential that
/// opened this response, even if the token source has rotated since then.
/// Leave successful results and the routing envelope untouched.
fn scrub_error<Q, R, N>(message: &mut JsonRpcMessage<Q, R, N>, secret: &Secret) -> bool {
    fn scrub_value(value: &mut serde_json::Value, secret: &Secret) {
        match value {
            serde_json::Value::String(text) => {
                if let Cow::Owned(clean) = redact(text, secret) {
                    *text = clean;
                }
            }
            serde_json::Value::Array(items) => {
                items.iter_mut().for_each(|item| scrub_value(item, secret));
            }
            serde_json::Value::Object(fields) => {
                for (key, mut value) in std::mem::take(fields) {
                    let key = match redact(&key, secret) {
                        Cow::Owned(clean) => clean,
                        Cow::Borrowed(_) => key,
                    };
                    scrub_value(&mut value, secret);
                    fields.insert(key, value);
                }
            }
            _ => {}
        }
    }
    let JsonRpcMessage::Error(error) = message else {
        return false;
    };
    if secret.is_none() {
        return false;
    }
    if let Cow::Owned(clean) = redact(&error.error.message, secret) {
        error.error.message = clean.into();
    }
    if let Some(data) = &mut error.error.data {
        scrub_value(data, secret);
    }
    true
}

/// The SDK's reqwest backend buffers entire non-SSE POST responses before decoding.
/// Keep the SDK transport worker and bound POST reads here.
#[derive(Clone)]
pub(crate) struct BoundedHttpClient {
    client: reqwest::Client,
    catalog: Arc<CatalogRequests>,
    token_source: Option<Arc<TokenSource>>,
    ledger: Option<Arc<Ledger>>,
    refused: Arc<AtomicBool>,
    expired: Option<Arc<AtomicBool>>,
}

// The SDK wraps a failed request into text, so the cause is read here, where the whole chain is.
fn connection_refused(error: &reqwest::Error) -> bool {
    let mut cause = std::error::Error::source(error);
    while let Some(source) = cause {
        if source
            .downcast_ref::<io::Error>()
            .is_some_and(|source| source.kind() == io::ErrorKind::ConnectionRefused)
        {
            return true;
        }
        cause = source.source();
    }
    false
}

impl BoundedHttpClient {
    pub(crate) fn new(token_source: Option<TokenSource>) -> Result<Self, reqwest::Error> {
        Ok(Self {
            client: reqwest::Client::builder()
                // Each server has its own client. Reuse one idle socket between tool calls.
                .pool_max_idle_per_host(1)
                // Redirects can disclose caller-supplied headers.
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            catalog: Arc::default(),
            token_source: token_source.map(Arc::new),
            ledger: None,
            refused: Arc::default(),
            expired: None,
        })
    }

    /// Let the supervisor retire the whole pinned connection, including its verified tools.
    pub(crate) fn track_expiry(&mut self) -> Arc<AtomicBool> {
        self.expired.get_or_insert_with(Arc::default).clone()
    }

    fn session_expired(&self) -> HttpError {
        if let Some(expired) = &self.expired {
            expired.store(true, Ordering::Release);
        }
        HttpError::SessionExpired
    }

    /// Set once a request of this client found nothing listening at the server's address.
    pub(crate) fn refusal(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.refused)
    }

    // Send `request` and note in the ledger the token it carried and the status it got, so a
    // refusal is seen even when what follows it fails.
    async fn dispatch(
        &self,
        request: RequestBuilder,
        token: Option<&str>,
    ) -> Result<Response, HttpError> {
        let response = request.send().await.map_err(|error| {
            if connection_refused(&error) {
                self.refused.store(true, Ordering::Relaxed);
            }
            HttpError::from(error)
        })?;
        if let Some(ledger) = &self.ledger {
            ledger.record(token, response.status());
        }
        Ok(response)
    }

    // The token the SDK supplies is sent as given unless a token source owns the header.
    fn static_token(
        &self,
        request: RequestBuilder,
        auth_token: Option<String>,
    ) -> (RequestBuilder, Secret) {
        match auth_token {
            Some(token) if self.token_source.is_none() => {
                (request.bearer_auth(&token), Some(Zeroizing::new(token)))
            }
            _ => (request, None),
        }
    }

    /// Record the token and the status of every request this client sends in `ledger`.
    pub(crate) fn with_ledger(mut self, ledger: Option<Arc<Ledger>>) -> Self {
        self.ledger = ledger;
        self
    }

    // `fixed` is the token `static_token` already put on `request`. Returns the token sent.
    async fn send(
        &self,
        request: RequestBuilder,
        fixed: Secret,
    ) -> Result<(Response, Secret), HttpError> {
        let command = match self.token_source.as_deref() {
            None => {
                let token = fixed.as_ref().map(|token| token.as_str());
                return Ok((self.dispatch(request, token).await?, fixed));
            }
            #[cfg(unix)]
            Some(TokenSource::File(file)) => {
                // Read per request: a rotated token needs no remount, and a 401 needs no
                // retry here because the next request reads the file again.
                let token = file
                    .read()
                    .map_err(|error| HttpError::Io(io::Error::other(format!("{error:#}"))))?;
                let response = self
                    .dispatch(request.bearer_auth(token.as_str()), Some(token.as_str()))
                    .await?;
                return Ok((response, Some(token)));
            }
            Some(TokenSource::Command(command)) => command,
        };
        let retry = request.try_clone().ok_or_else(|| {
            HttpError::Io(io::Error::other("could not prepare retryable HTTP request"))
        })?;
        let credential_error = |error| HttpError::Io(io::Error::other(format!("{error:#}")));
        let token = command.token().await.map_err(credential_error)?;
        let response = self
            .dispatch(request.bearer_auth(&*token), Some(&*token))
            .await?;
        if response.status() != StatusCode::UNAUTHORIZED {
            return Ok((response, Some(Zeroizing::new(token.to_string()))));
        }
        drop(response);
        // A 401 rejects the request before execution. Preserve the request and
        // session IDs and retry once, including for tools/call.
        let token = command
            .after_rejection(&token)
            .await
            .map_err(credential_error)?;
        let response = self
            .dispatch(retry.bearer_auth(&*token), Some(&*token))
            .await?;
        Ok((response, Some(Zeroizing::new(token.to_string()))))
    }

    fn decode(&self, body: &[u8], secret: &Secret) -> serde_json::Result<ServerJsonRpcMessage> {
        let mut message = if self.catalog.pending() {
            self.catalog.decode(serde_json::from_slice(body)?)?
        } else {
            serde_json::from_slice(body)?
        };
        scrub_error(&mut message, secret);
        Ok(message)
    }

    fn prepare_sse(&self, stream: BoxedSseResponse, secret: Secret) -> BoxedSseResponse {
        const MIN_RETRY_MS: u64 = ExponentialBackoff::DEFAULT_DURATION.as_millis() as u64;
        let catalog = self.catalog.clone();
        stream
            .map(move |event| {
                event.map(|mut event| {
                    // The SDK keeps the last server retry interval across reconnects.
                    event.retry = event.retry.map(|retry| retry.max(MIN_RETRY_MS));
                    let tracked = catalog.pending()
                        && matches!(event.event.as_deref(), None | Some("") | Some("message"));
                    // A JSON-RPC error needs an "error" key. Only Unicode
                    // escapes can hide those letters in a JSON member name.
                    if let Some(data) = &mut event.data
                        && (tracked
                            || (secret.is_some()
                                && (data.contains(r#""error""#) || data.contains(r"\u"))))
                        && let Ok(mut message) = serde_json::from_str::<RawMessage>(data)
                        && ((tracked && catalog.preserve(&mut message))
                            || scrub_error(&mut message, &secret))
                    {
                        *data = serde_json::to_string(&message).expect("serializing a JSON reply");
                    }
                    event
                })
            })
            .boxed()
    }
}

impl StreamableHttpClient for BoundedHttpClient {
    type Error = reqwest::Error;

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_token: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<BoxedSseResponse, HttpError> {
        self.get_stream_with_max_sse_event_size(
            uri,
            session_id,
            last_event_id,
            auth_token,
            headers,
            MAX_BODY,
        )
        .await
    }

    async fn get_stream_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_token: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
        max_event_size: usize,
    ) -> Result<BoxedSseResponse, HttpError> {
        let max_event_size = max_event_size.min(MAX_BODY);
        let mut request = self
            .client
            .get(uri.as_ref())
            .header(ACCEPT, [EVENT_STREAM_MIME_TYPE, JSON_MIME_TYPE].join(", "));
        if let Some(session_id) = &session_id {
            request = request.header(HEADER_SESSION_ID, session_id.as_ref());
        }
        if let Some(last_event_id) = last_event_id {
            request = request.header(HEADER_LAST_EVENT_ID, last_event_id);
        }
        let (request, secret) = self.static_token(request, auth_token);
        let (response, secret) = self
            .send(
                custom_headers(request, headers, self.token_source.is_some())?,
                secret,
            )
            .await?;
        if response.status() == StatusCode::METHOD_NOT_ALLOWED {
            return Err(HttpError::ServerDoesNotSupportSse);
        }
        if response.status() == StatusCode::NOT_FOUND && session_id.is_some() {
            return Err(self.session_expired());
        }
        // A token source already retried after refreshing. Keep a second 401 retryable
        // so the SSE worker can reconnect with backoff.
        if response.status() != StatusCode::UNAUTHORIZED || self.token_source.is_none() {
            check_auth_challenge(&response, &secret)?;
        }
        if let Some(error) = http_status_error(response.status(), response.headers(), &secret) {
            return Err(error.into());
        }
        let response = response.error_for_status()?;
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned());
        if !content_type.as_deref().is_some_and(|ty| {
            has_media_type(ty, EVENT_STREAM_MIME_TYPE) || has_media_type(ty, JSON_MIME_TYPE)
        }) {
            return Err(HttpError::UnexpectedContentType(
                content_type.map(|value| redact(&value, &secret).into_owned()),
            ));
        }
        let stream = bounded_sse(response, max_event_size);
        Ok(self.prepare_sse(stream, secret))
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        auth_token: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), HttpError> {
        let request = self
            .client
            .delete(uri.as_ref())
            .header(HEADER_SESSION_ID, session_id.as_ref());
        let (request, secret) = self.static_token(request, auth_token);
        let (response, _) = self
            .send(
                custom_headers(request, headers, self.token_source.is_some())?,
                secret,
            )
            .await?;
        if response.status() != StatusCode::METHOD_NOT_ALLOWED {
            response.error_for_status()?;
        }
        Ok(())
    }

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_token: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<PostResponse, HttpError> {
        self.post_message_with_max_sse_event_size(
            uri, message, session_id, auth_token, headers, MAX_BODY,
        )
        .await
    }

    async fn post_message_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_token: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
        max_event_size: usize,
    ) -> Result<PostResponse, HttpError> {
        let mut limits = StreamableHttpResponseLimits::default();
        limits.max_sse_event_size = max_event_size;
        limits.max_json_response_size = MAX_BODY;
        limits.max_error_response_size = MAX_BODY;
        self.post_message_with_response_limits(
            uri, message, session_id, auth_token, headers, limits,
        )
        .await
    }

    async fn post_message_with_response_limits(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_token: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
        limits: StreamableHttpResponseLimits,
    ) -> Result<PostResponse, HttpError> {
        let request = self
            .client
            .post(uri.as_ref())
            .header(ACCEPT, [EVENT_STREAM_MIME_TYPE, JSON_MIME_TYPE].join(", "));
        // A per-request token source supplies the header in `send`; a second one would duplicate it.
        let (request, secret) = self.static_token(request, auth_token);
        let mut request = custom_headers(request, headers, self.token_source.is_some())?;
        if let Some(session_id) = &session_id {
            request = request.header(HEADER_SESSION_ID, session_id.as_ref());
        }
        self.catalog.sent(&message);
        let (response, secret) = self.send(request.json(&message), secret).await?;
        let status = response.status();
        check_auth_challenge(&response, &secret)?;

        let expects_reply = matches!(message, ClientJsonRpcMessage::Request(_));
        if matches!(status, StatusCode::ACCEPTED | StatusCode::NO_CONTENT)
            || (status.is_success() && !expects_reply && response.content_length() == Some(0))
        {
            return Ok(PostResponse::Accepted);
        }
        if status == StatusCode::NOT_FOUND && session_id.is_some() {
            return Err(self.session_expired());
        }
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .map(|header| String::from_utf8_lossy(header.as_bytes()).into_owned());
        let response_session = response
            .headers()
            .get(HEADER_SESSION_ID)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let is_json = content_type
            .as_deref()
            .is_some_and(|ty| has_media_type(ty, JSON_MIME_TYPE));
        let json_limit = limits.max_json_response_size.min(MAX_BODY);
        let error_limit = limits.max_error_response_size.min(MAX_BODY);

        if !status.is_success() {
            // Sessionless discovery can be rejected by a legacy server or by middleware.
            // Attach its error to the discovery request ID so the SDK can choose its fallback.
            let discovery_id = if session_id.is_none()
                && status.is_client_error()
                && !matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
                && let ClientJsonRpcMessage::Request(request) = &message
                && matches!(request.request, ClientRequest::DiscoverRequest(_))
            {
                Some(&request.id)
            } else {
                None
            };
            if discovery_id.is_none() && !is_json {
                return Err(HttpError::UnexpectedServerResponse(
                    format!("HTTP {status}").into(),
                ));
            }
            let body = bounded_body(response, if is_json { json_limit } else { error_limit })
                .await
                .map_err(|error| {
                    HttpError::UnexpectedServerResponse(format!("HTTP {status}: {error}").into())
                })?;
            let parsed = self.decode(&body, &secret);
            let diagnostic = || preview(&body, &secret);
            if let Some(id) = discovery_id {
                let error = match parsed {
                    Ok(ServerJsonRpcMessage::Error(error)) => error.error,
                    _ => ErrorData::invalid_request(
                        format!(
                            "server/discover rejected with HTTP {status}: {}",
                            diagnostic()
                        ),
                        None,
                    ),
                };
                return Ok(PostResponse::Json(
                    ServerJsonRpcMessage::error(error, Some(id.clone())),
                    None,
                ));
            }
            if let Ok(error @ ServerJsonRpcMessage::Error(_)) = parsed {
                return Ok(PostResponse::Json(error, response_session));
            }
            return Err(HttpError::UnexpectedServerResponse(
                format!("HTTP {status}: {}", diagnostic()).into(),
            ));
        }

        if is_json {
            let body = bounded_body(response, json_limit).await?;
            return match self.decode(&body, &secret) {
                Ok(message) => Ok(PostResponse::Json(message, response_session)),
                Err(_) if !expects_reply => Ok(PostResponse::Accepted),
                Err(error) => {
                    let reason = if secret.is_some() {
                        format!(
                            "{:?} at line {} column {}",
                            error.classify(),
                            error.line(),
                            error.column()
                        )
                    } else {
                        error.to_string()
                    };
                    Err(HttpError::UnexpectedServerResponse(
                        format!(
                            "invalid JSON-RPC response: {reason}: {}",
                            preview(&body, &secret)
                        )
                        .into(),
                    ))
                }
            };
        }
        if content_type
            .as_deref()
            .is_some_and(|ty| has_media_type(ty, EVENT_STREAM_MIME_TYPE))
        {
            return Ok(PostResponse::Sse(
                self.prepare_sse(
                    bounded_sse(response, limits.max_sse_event_size.min(MAX_BODY)),
                    secret,
                ),
                response_session,
            ));
        }
        Err(HttpError::UnexpectedContentType(
            content_type.map(|value| redact(&value, &secret).into_owned()),
        ))
    }
}

/// `owns_authorization`: a per-request token source sets `Authorization`, so a caller-supplied
/// one would make a second header.
fn custom_headers(
    mut request: RequestBuilder,
    headers: HashMap<HeaderName, HeaderValue>,
    owns_authorization: bool,
) -> Result<RequestBuilder, HttpError> {
    for (name, value) in headers {
        if matches!(name.as_str(), "accept" | "mcp-session-id" | "last-event-id")
            || (owns_authorization && name == AUTHORIZATION)
        {
            return Err(HttpError::ReservedHeaderConflict(name.to_string()));
        }
        request = request.header(name, value);
    }
    Ok(request)
}

fn check_auth_challenge(response: &Response, secret: &Secret) -> Result<(), HttpError> {
    let status = response.status();
    if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
        && let Some(challenge) = response.headers().get(WWW_AUTHENTICATE)
    {
        let challenge = challenge.to_str().map_err(|_| {
            HttpError::UnexpectedServerResponse("invalid www-authenticate header value".into())
        })?;
        let challenge = redact(challenge, secret);
        return Err(if status == StatusCode::UNAUTHORIZED {
            HttpError::AuthRequired(AuthRequiredError::new(challenge.into_owned()))
        } else {
            HttpError::InsufficientScope(InsufficientScopeError::new(
                challenge.to_string(),
                required_scope(&challenge),
            ))
        });
    }
    Ok(())
}

// The SDK client types a 429 or 5xx on the SSE open as `HttpStatusError`, with the first
// `Retry-After` value unless it reflects a credential or is not UTF-8, so the SSE worker can pace its reconnect. This is the
// SDK's private `http_status_error`; `HttpStatusError::new` drops a value over 128 bytes.
fn http_status_error(
    status: StatusCode,
    headers: &HeaderMap,
    secret: &Secret,
) -> Option<HttpStatusError> {
    if status != StatusCode::TOO_MANY_REQUESTS && !status.is_server_error() {
        return None;
    }
    let retry_after = headers
        .get(RETRY_AFTER)
        .and_then(|value| std::str::from_utf8(value.as_bytes()).ok())
        .filter(|value| matches!(redact(value, secret), Cow::Borrowed(_)))
        .map(str::to_owned);
    Some(HttpStatusError::new(status.as_u16(), retry_after))
}

fn has_media_type(header: &str, expected: &str) -> bool {
    let essence = header.split_once(';').map_or(header, |(value, _)| value);
    essence.trim().eq_ignore_ascii_case(expected)
}

fn required_scope(challenge: &str) -> Option<String> {
    let start = challenge.to_ascii_lowercase().find("scope=")? + "scope=".len();
    let scope = &challenge[start..];
    if let Some(quoted) = scope.strip_prefix('"') {
        return quoted.split_once('"').map(|(value, _)| value.to_owned());
    }
    let value = scope
        .split(|c: char| c == ',' || c == ';' || c.is_whitespace())
        .next()?;
    (!value.is_empty()).then(|| value.to_owned())
}

fn preview<'a>(body: &'a [u8], secret: &Secret) -> Cow<'a, str> {
    // An invalid document can reflect the credential in an escaped form.
    // Literal replacement cannot make a raw body safe to print.
    if secret.is_some() {
        return Cow::Borrowed(REDACTED);
    }
    if body.is_empty() {
        return "<empty>".into();
    }
    let text = String::from_utf8_lossy(body);
    let mut end = text.len().min(256);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    Cow::Owned(text[..end].to_owned())
}

async fn bounded_body(mut response: Response, limit: usize) -> Result<Vec<u8>, HttpError> {
    let too_large = || {
        HttpError::UnexpectedServerResponse(
            format!("HTTP response body exceeds {limit} bytes").into(),
        )
    };
    if response
        .content_length()
        .is_some_and(|len| len > limit as u64)
    {
        return Err(too_large());
    }
    let mut body = Vec::<u8>::new();
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > limit - body.len() {
            return Err(too_large());
        }
        let needed = body.len() + chunk.len();
        if needed > body.capacity() {
            let capacity = needed.max(body.capacity().saturating_mul(2)).min(limit);
            body.reserve_exact(capacity - body.len());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[derive(Default)]
struct EventBytes {
    completed_lines: usize,
    current_line: usize,
    comment: bool,
    previous_cr: bool,
}

impl EventBytes {
    fn observe(&mut self, chunk: &[u8], limit: usize) -> io::Result<()> {
        for &byte in chunk {
            if std::mem::take(&mut self.previous_cr) && byte == b'\n' {
                continue;
            }
            match byte {
                b'\r' | b'\n' => {
                    self.previous_cr = byte == b'\r';
                    if self.current_line == 0 {
                        self.completed_lines = 0;
                    } else if !self.comment {
                        self.completed_lines =
                            self.completed_lines.saturating_add(self.current_line + 1);
                    }
                    self.current_line = 0;
                }
                _ => {
                    if self.current_line == 0 {
                        self.comment = byte == b':';
                    }
                    self.current_line += 1;
                }
            }
            if self.completed_lines.saturating_add(self.current_line) > limit {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("SSE event exceeds {limit} bytes"),
                ));
            }
        }
        Ok(())
    }
}

fn bounded_sse(response: Response, limit: usize) -> BoxedSseResponse {
    // Check bytes before handing them to the SSE parser. Bound unfinished lines, including
    // comments, and reset the accumulated count at each blank line.
    let stream = response
        .bytes_stream()
        .scan(Some(EventBytes::default()), move |state, chunk| {
            let Some(mut bytes) = state.take() else {
                return ready(None);
            };
            let bounded = chunk.map_err(io::Error::other).and_then(|chunk| {
                bytes.observe(&chunk, limit)?;
                *state = Some(bytes);
                Ok(chunk)
            });
            ready(Some(bounded))
        });
    SseStream::from_bytes_stream(stream).boxed()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    #[cfg(unix)]
    use crate::credential::Outcome;
    use crate::credential::TokenCommand;
    #[cfg(unix)]
    use crate::token::TokenFile;

    use rmcp::model::{
        CustomRequest, DiscoverRequest, PingRequest, RequestId, ServerNotification, ServerResult,
    };
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
    use rmcp::transport::{StreamableHttpClientTransport, Transport};
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    use super::*;

    // A failed connection can leave the server in accept even after the client returns.
    async fn exchange<S: Future, C: Future>(serve: S, request: C) -> (S::Output, C::Output) {
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(serve, request)
        })
        .await
        .expect("timed out waiting for the HTTP fixture and client")
    }

    async fn serve_response(listener: &TcpListener, response: &str) -> String {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = BufReader::new(socket);
        let mut headers = String::new();
        loop {
            let len = socket.read_line(&mut headers).await.unwrap();
            assert_ne!(len, 0);
            if &headers[headers.len() - len..] == "\r\n" {
                break;
            }
        }
        // Each fixture socket serves one request. Consume the body before closing
        // and prevent the client from pooling a socket we are about to drop.
        if let Some(length) = headers
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find_map(|(name, value)| {
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().unwrap())
            })
        {
            let mut body = vec![0; length];
            tokio::io::AsyncReadExt::read_exact(&mut socket, &mut body)
                .await
                .unwrap();
        }
        let response = response.replacen("\r\n", "\r\nConnection: close\r\n", 1);
        socket.write_all(response.as_bytes()).await.unwrap();
        headers
    }

    fn sse_response(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    // The SDK client types a 429 or 5xx on the SSE open as `HttpStatusError` with its bounded
    // `Retry-After`; any other refusal stays a plain status error. A static token takes this
    // path too. Mutation: drop the `http_status_error` check in `get_stream_with_max_sse_event_size`
    // -> RED.
    #[tokio::test]
    async fn an_sse_open_types_429_and_5xx_with_the_retry_after() {
        let long = "9".repeat(129);
        let cases = [
            (
                "503 Service Unavailable",
                Some("echo-synthetic"),
                Some((503, None)),
            ),
            ("429 Too Many Requests", Some("17"), Some((429, Some("17")))),
            ("503 Service Unavailable", None, Some((503, None))),
            (
                "500 Internal Server Error",
                Some(long.as_str()),
                Some((500, None)),
            ),
            ("400 Bad Request", Some("17"), None),
        ];
        for (status, retry_after, expected) in cases {
            let extra =
                retry_after.map_or(String::new(), |value| format!("Retry-After: {value}\r\n"));
            let reply = format!("HTTP/1.1 {status}\r\n{extra}Content-Length: 0\r\n\r\n");
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url: Arc<str> = format!("http://{}/mcp", listener.local_addr().unwrap()).into();
            let client = BoundedHttpClient::new(None).unwrap();
            let (_, stream) = exchange(
                serve_response(&listener, &reply),
                client.get_stream(url, None, None, Some("synthetic".into()), HashMap::new()),
            )
            .await;
            match (stream.err().unwrap(), expected) {
                (HttpError::HttpStatus(error), Some((code, retry))) => {
                    assert_eq!(error.status, code, "{status}");
                    assert_eq!(error.retry_after.as_deref(), retry, "{status}");
                }
                (HttpError::Client(_), None) => {}
                (error, _) => panic!("{status}: {error:?}"),
            }
        }
    }

    #[tokio::test]
    async fn consecutive_requests_reuse_the_open_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let client = BoundedHttpClient::new(None).unwrap();
        let serve = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(socket);
            for _ in 0..2 {
                let mut line = String::new();
                loop {
                    line.clear();
                    if reader.read_line(&mut line).await.unwrap() == 0 {
                        return false;
                    }
                    if line == "\r\n" {
                        break;
                    }
                }
                reader
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                    .await
                    .unwrap();
                reader.flush().await.unwrap();
            }
            true
        });
        for _ in 0..2 {
            let reply = tokio::time::timeout(
                Duration::from_secs(5),
                client.dispatch(client.client.get(&url), None),
            )
            .await
            .unwrap()
            .expect("request must reach the server");
            assert_eq!(reply.bytes().await.unwrap().as_ref(), b"ok");
        }
        assert!(serve.await.unwrap(), "client closed the first connection");
    }

    #[tokio::test]
    async fn only_a_refused_connection_sets_the_refusal() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let client = BoundedHttpClient::new(None).unwrap();
        let refused = client.refusal();
        let url = format!("http://{address}/mcp");

        // Close the successful connection explicitly so the next request must connect
        // again instead of racing a reset on a pooled socket.
        exchange(
            serve_response(&listener, "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n"),
            async { client.send(client.client.get(&url), None).await.unwrap() },
        )
        .await;
        assert!(!refused.load(Ordering::Relaxed));

        drop(listener);
        let error = client
            .send(client.client.get(url), None)
            .await
            .err()
            .unwrap();
        assert!(refused.load(Ordering::Relaxed), "{error:?}");
    }

    #[tokio::test]
    async fn credential_helper_recovers_sse_after_two_reconnect_rejections() {
        let dir = tempfile::tempdir().unwrap();
        let token = dir.path().join("token");
        std::fs::write(&token, "initial").unwrap();
        let helper = crate::helper_process::python_helper(
            dir.path(),
            "from pathlib import Path\nprint(Path(__file__).with_name('token').read_text())\n",
        );
        let client = BoundedHttpClient::new(Some(TokenSource::Command(TokenCommand::new(
            helper,
            Arc::default(),
        ))))
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = StreamableHttpClientTransportConfig::with_uri(format!(
            "http://{}",
            listener.local_addr().unwrap()
        ));
        let mut transport = StreamableHttpClientTransport::with_client(client, config);
        let serve = async {
            let initialize = concat!(
                r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-11-25","capabilities":{},"#,
                r#""serverInfo":{"name":"fixture","version":"1"}}}"#,
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: fixture\r\nContent-Length: {}\r\n\r\n{initialize}",
                initialize.len()
            );
            let accepted = "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n";
            serve_response(&listener, &response).await;
            serve_response(&listener, accepted).await;
            serve_response(&listener, &sse_response("id: first\n\n")).await;
            std::fs::write(&token, "rotated").unwrap();

            let rejected = "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Bearer error=\"invalid_token\"\r\nContent-Length: 0\r\n\r\n";
            let recovered = sse_response(concat!(
                r#"data: {"jsonrpc":"2.0","method":"notifications/resources/list_changed"}"#,
                "\n\n",
            ));
            for (response, token) in [
                (rejected, "initial"),
                (rejected, "rotated"),
                (&recovered, "rotated"),
            ] {
                let headers = serve_response(&listener, response).await;
                assert!(headers.starts_with("GET "));
                assert!(headers.contains("last-event-id: first\r\n"));
                assert!(headers.contains(&format!("authorization: Bearer {token}\r\n")));
            }
            let delete = serve_response(&listener, accepted).await;
            assert!(delete.starts_with("DELETE "), "{delete}");
            assert_eq!(delete.matches("authorization:").count(), 1, "{delete}");
            assert!(
                delete.contains("authorization: Bearer rotated\r\n"),
                "{delete}"
            );
        };
        let receive = async {
            let initialize = json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {"protocolVersion": "2025-11-25", "capabilities": {},
                           "clientInfo": {"name": "fixture", "version": "1"}},
            });
            transport
                .send(serde_json::from_value(initialize).unwrap())
                .await
                .unwrap();
            assert!(matches!(
                transport.receive().await,
                Some(ServerJsonRpcMessage::Response(_))
            ));
            let initialized = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
            transport
                .send(serde_json::from_value(initialized).unwrap())
                .await
                .unwrap();
            assert!(
                matches!(transport.receive().await, Some(ServerJsonRpcMessage::Notification(message))
                if matches!(message.notification, ServerNotification::ResourceListChangedNotification(_)))
            );
            transport.close().await.unwrap();
        };
        tokio::time::timeout(Duration::from_secs(15), async {
            tokio::join!(serve, receive)
        })
        .await
        .expect("the shared SSE stream should deliver a notification after reconnecting");
    }

    #[tokio::test]
    async fn limits_server_retry_on_post_and_both_get_paths() {
        let dir = tempfile::tempdir().unwrap();
        let helper = crate::helper_process::python_helper(dir.path(), "print('fixture-token')\n");
        let helper_client = BoundedHttpClient::new(Some(TokenSource::Command(TokenCommand::new(
            helper,
            Arc::default(),
        ))))
        .unwrap();
        let static_client = BoundedHttpClient::new(None).unwrap();
        let response = sse_response("retry: 0\n\nretry: 250\n\nretry: 1250\n\ndata: example\n\n");

        for (client, post) in [
            (&static_client, false),
            (&helper_client, false),
            (&static_client, true),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let uri: Arc<str> = format!("http://{}", listener.local_addr().unwrap()).into();
            let request = async {
                if post {
                    let message = ClientJsonRpcMessage::request(
                        ClientRequest::PingRequest(PingRequest::default()),
                        RequestId::Number(1),
                    );
                    let PostResponse::Sse(events, _) = client
                        .post_message(uri, message, None, None, HashMap::new())
                        .await
                        .unwrap()
                    else {
                        panic!("expected a POST SSE response");
                    };
                    events
                } else {
                    client
                        .get_stream(uri, None, None, None, HashMap::new())
                        .await
                        .unwrap()
                }
            };
            tokio::time::timeout(Duration::from_secs(10), async {
                let (_, mut events) = tokio::join!(serve_response(&listener, &response), request);
                for retry in [Some(1000), Some(1000), Some(1250), None] {
                    assert_eq!(events.next().await.unwrap().unwrap().retry, retry);
                }
                assert!(events.next().await.is_none());
            })
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn rejects_advertised_and_streamed_oversize_before_eof() {
        let client = BoundedHttpClient::new(None).unwrap();
        for status in [StatusCode::OK, StatusCode::BAD_REQUEST] {
            for chunked in [false, true] {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let url = format!("http://{}", listener.local_addr().unwrap()).into();
                let serve = async {
                    let (socket, _) = listener.accept().await.unwrap();
                    let mut socket = BufReader::new(socket);
                    let mut line = String::new();
                    loop {
                        line.clear();
                        assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                        if line == "\r\n" {
                            break;
                        }
                    }
                    let framing = if chunked {
                        "Transfer-Encoding: chunked".to_owned()
                    } else {
                        format!("Content-Length: {}", MAX_BODY + 1)
                    };
                    let head = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{framing}\r\n\r\n"
                    );
                    socket.write_all(head.as_bytes()).await.unwrap();
                    if chunked {
                        let chunk = vec![b' '; MAX_BODY / 4];
                        let chunk_start = format!("{:x}\r\n", chunk.len());
                        for _ in 0..4 {
                            socket.write_all(chunk_start.as_bytes()).await.unwrap();
                            socket.write_all(&chunk).await.unwrap();
                            socket.write_all(b"\r\n").await.unwrap();
                        }
                        socket.write_all(b"1\r\n \r\n").await.unwrap();
                    }
                    // Keep the connection open so the client cannot rely on EOF to reject it.
                    std::future::pending::<()>().await;
                };
                let request = async {
                    let message = ClientJsonRpcMessage::request(
                        ClientRequest::PingRequest(PingRequest::default()),
                        RequestId::Number(1),
                    );
                    client
                        .post_message(url, message, None, None, HashMap::new())
                        .await
                        .unwrap_err()
                };
                let err = tokio::time::timeout(Duration::from_secs(5), async {
                    tokio::select! {
                        error = request => error,
                        _ = serve => unreachable!(),
                    }
                })
                .await
                .expect("server is still holding the response open");
                assert!(err.to_string().contains("body exceeds"), "{err}");
                if !status.is_success() {
                    assert!(err.to_string().contains(status.as_str()), "{err}");
                }
            }
        }
    }

    #[tokio::test]
    async fn post_matches_media_type_essence_case_insensitively() {
        let client = BoundedHttpClient::new(None).unwrap();
        let json = r#"{"jsonrpc":"2.0","id":1,"result":{}}"#;
        let sse = format!("data: {json}\n\n");
        for (content_type, body, expected) in [
            (
                "Application/JSON; charset=utf-8",
                json,
                Some(JSON_MIME_TYPE),
            ),
            (
                "Text/Event-Stream; charset=utf-8",
                sse.as_str(),
                Some(EVENT_STREAM_MIME_TYPE),
            ),
            ("application/json-extra", json, None),
            ("text/event-stream-extra", sse.as_str(), None),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap()).into();
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let message = ClientJsonRpcMessage::request(
                ClientRequest::PingRequest(PingRequest::default()),
                RequestId::Number(1),
            );
            let (_, result) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(
                    serve_response(&listener, &reply),
                    client.post_message(url, message, None, None, HashMap::new())
                )
            })
            .await
            .unwrap();
            match (expected, result) {
                (Some(JSON_MIME_TYPE), Ok(PostResponse::Json(..))) => {}
                (Some(EVENT_STREAM_MIME_TYPE), Ok(PostResponse::Sse(mut events, _))) => {
                    let event = events.next().await.unwrap().unwrap();
                    assert_eq!(event.data.as_deref(), Some(json));
                }
                (None, Err(HttpError::UnexpectedContentType(actual))) => {
                    assert_eq!(actual.as_deref(), Some(content_type));
                }
                (_, result) => panic!("unexpected response for {content_type}: {result:?}"),
            }
        }
    }

    #[tokio::test]
    async fn transport_post_applies_all_limits_and_preserves_catalog_results() {
        let client = BoundedHttpClient::new(None).unwrap();
        let catalog = json!({"skills": [], "nextCursor": "next", "extra": true});
        let json = json!({"jsonrpc": "2.0", "id": 1, "result": catalog}).to_string();
        let sse = format!("data: {json}\n\n");
        let ok = StatusCode::OK;
        let bad = StatusCode::BAD_REQUEST;
        for (status, media, body, limit, error) in [
            (ok, JSON_MIME_TYPE, json.as_str(), json.len(), None),
            (ok, JSON_MIME_TYPE, json.as_str(), 8, Some("body exceeds 8")),
            (
                bad,
                JSON_MIME_TYPE,
                json.as_str(),
                8,
                Some("body exceeds 8"),
            ),
            (
                bad,
                "text/plain",
                "legacy discovery rejection",
                4,
                Some("body exceeds 4"),
            ),
            (ok, EVENT_STREAM_MIME_TYPE, sse.as_str(), sse.len(), None),
            (
                ok,
                EVENT_STREAM_MIME_TYPE,
                sse.as_str(),
                16,
                Some("event exceeds 16"),
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap()).into();
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {media}\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let request = if status == bad {
                ClientRequest::DiscoverRequest(DiscoverRequest::default())
            } else {
                ClientRequest::CustomRequest(CustomRequest::new(
                    crate::catalog_result::LIST_SKILLS,
                    None,
                ))
            };
            let message = ClientJsonRpcMessage::request(request, RequestId::Number(1));
            let mut limits = StreamableHttpResponseLimits::default();
            limits.max_json_response_size = if media == JSON_MIME_TYPE { limit } else { 1 };
            limits.max_error_response_size = 4;
            limits.max_sse_event_size = if media == EVENT_STREAM_MIME_TYPE {
                limit
            } else {
                1
            };
            tokio::time::timeout(Duration::from_secs(5), async {
                let (_, response) = tokio::join!(
                    serve_response(&listener, &reply),
                    client.post_message_with_response_limits(
                        url,
                        message,
                        None,
                        None,
                        HashMap::new(),
                        limits
                    ),
                );
                let message = match response {
                    Ok(PostResponse::Json(message, _)) => message,
                    Ok(PostResponse::Sse(mut events, _)) => match events.next().await.unwrap() {
                        Ok(event) => serde_json::from_str(&event.data.unwrap()).unwrap(),
                        Err(actual) => {
                            assert!(actual.to_string().contains(error.unwrap()), "{actual}");
                            return;
                        }
                    },
                    Err(actual) => {
                        assert!(actual.to_string().contains(error.unwrap()), "{actual}");
                        return;
                    }
                    Ok(other) => panic!("unexpected response: {other:?}"),
                };
                assert!(error.is_none(), "expected {error:?}");
                let ServerJsonRpcMessage::Response(response) = message else {
                    panic!("expected a JSON-RPC response")
                };
                let ServerResult::CustomResult(result) = response.result else {
                    panic!("expected a raw catalog result")
                };
                assert_eq!(
                    result.0.get(crate::catalog_result::RAW_CATALOG),
                    Some(&catalog)
                );
            })
            .await
            .unwrap();
        }
    }

    #[test]
    fn sse_limit_spans_chunks_and_resets_at_blank_lines() {
        let mut bytes = EventBytes::default();
        bytes.observe(b"data: 1\r", 8).unwrap();
        bytes.observe(b"\n\r\ndata: 2\n", 8).unwrap();
        assert!(bytes.observe(b"x", 8).is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bearer_token_file_is_read_per_request_so_rotation_needs_no_remount() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        let write = |body: &str| {
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        };
        write("first-token\n");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url: Arc<str> = format!("http://{}", listener.local_addr().unwrap()).into();
        // Answer each POST with 202 and report the Authorization header it carried.
        let serve = async {
            let mut seen = Vec::new();
            for _ in 0..2 {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let mut auth = None;
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    socket.read_line(&mut line).await.unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    let lower = line.to_ascii_lowercase();
                    if let Some(value) = lower.strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                    if lower.starts_with("authorization:") {
                        assert!(auth.is_none(), "duplicate Authorization header");
                        auth = Some(line.split_once(':').unwrap().1.trim().to_owned());
                    }
                }
                let mut body = vec![0; length];
                tokio::io::AsyncReadExt::read_exact(&mut socket, &mut body)
                    .await
                    .unwrap();
                socket
                    .write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n")
                    .await
                    .unwrap();
                seen.push(auth);
            }
            seen
        };
        let client =
            BoundedHttpClient::new(Some(TokenSource::File(TokenFile::new(&path)))).unwrap();
        let send = async {
            let ping = || {
                ClientJsonRpcMessage::request(
                    ClientRequest::PingRequest(PingRequest::default()),
                    RequestId::Number(1),
                )
            };
            // The SDK-supplied token is ignored in favour of the file.
            client
                .post_message(
                    url.clone(),
                    ping(),
                    None,
                    Some("sdk-token".into()),
                    HashMap::new(),
                )
                .await
                .unwrap();
            write("rotated-token");
            client
                .post_message(url.clone(), ping(), None, None, HashMap::new())
                .await
                .unwrap();
        };
        let (seen, ()) = exchange(serve, send).await;
        assert_eq!(
            seen,
            [
                Some("Bearer first-token".to_owned()),
                Some("Bearer rotated-token".to_owned())
            ]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unreadable_token_file_fails_the_request_without_leaking() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        std::fs::write(&path, "hunter2hunter2").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        // Nothing listens on this port: only the token check can produce the error below.
        let url: Arc<str> = "http://127.0.0.1:1".into();
        let client =
            BoundedHttpClient::new(Some(TokenSource::File(TokenFile::new(&path)))).unwrap();
        let message = ClientJsonRpcMessage::request(
            ClientRequest::PingRequest(PingRequest::default()),
            RequestId::Number(1),
        );
        let error = client
            .post_message(url, message, None, None, HashMap::new())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("group- or world-accessible"), "{error}");
        assert!(!error.contains("hunter2"), "{error}");
    }

    #[cfg(unix)]
    fn token_file_client(dir: &std::path::Path, token: &str) -> BoundedHttpClient {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("token");
        std::fs::write(&path, token).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        BoundedHttpClient::new(Some(TokenSource::File(TokenFile::new(&path)))).unwrap()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn token_file_reaches_the_sse_get_and_the_session_delete_once() {
        let dir = tempfile::tempdir().unwrap();
        let client = token_file_client(dir.path(), "file-token\n");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url: Arc<str> = format!("http://{}/mcp", listener.local_addr().unwrap()).into();
        let serve = async {
            let get = serve_response(&listener, &sse_response("data: x\n\n")).await;
            let delete =
                serve_response(&listener, "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").await;
            (get, delete)
        };
        let send = async {
            // The SDK-supplied token must not become a second header on either path.
            let _stream = client
                .get_stream(
                    url.clone(),
                    Some("s".into()),
                    None,
                    Some("sdk-token".into()),
                    HashMap::new(),
                )
                .await
                .unwrap();
            client
                .delete_session(
                    url.clone(),
                    "s".into(),
                    Some("sdk-token".into()),
                    HashMap::new(),
                )
                .await
                .unwrap();
        };
        let ((get, delete), ()) = exchange(serve, send).await;
        for (request, method) in [(get, "GET "), (delete, "DELETE ")] {
            assert!(request.starts_with(method), "{request}");
            assert_eq!(request.matches("authorization:").count(), 1, "{request}");
            assert!(
                request.contains("authorization: Bearer file-token\r\n"),
                "{request}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_token_source_owns_the_authorization_header() {
        let dir = tempfile::tempdir().unwrap();
        let client = token_file_client(dir.path(), "file-token");
        // Nothing listens: the conflict must be found before any request is sent.
        let url: Arc<str> = "http://127.0.0.1:1/mcp".into();
        let headers = HashMap::from([(AUTHORIZATION, HeaderValue::from_static("Bearer other"))]);
        let error = client
            .post_message(
                url.clone(),
                ClientJsonRpcMessage::request(
                    ClientRequest::PingRequest(PingRequest::default()),
                    RequestId::Number(1),
                ),
                None,
                None,
                headers.clone(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(error, HttpError::ReservedHeaderConflict(_)),
            "{error}"
        );
        let error = client
            .delete_session(url, "s".into(), None, headers)
            .await
            .unwrap_err();
        assert!(
            matches!(error, HttpError::ReservedHeaderConflict(_)),
            "{error}"
        );
    }

    #[cfg(unix)]
    fn ledger(dir: &std::path::Path) -> Arc<Ledger> {
        let key = crate::catalog_cache::DigestKey::open(&dir.join("cache")).unwrap();
        Arc::new(Ledger::new(Arc::new(key)))
    }

    #[cfg(unix)]
    fn ping() -> ClientJsonRpcMessage {
        ClientJsonRpcMessage::request(
            ClientRequest::PingRequest(PingRequest::default()),
            RequestId::Number(1),
        )
    }

    // A 401 or 403 whose body is a JSON-RPC error reaches the SDK as a reply, with no
    // WWW-Authenticate challenge to type it. Only the status says the credential was refused.
    // Mutation: drop the `ledger.record` call in `dispatch` -> this test goes RED.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_refusal_is_recorded_by_its_status_whatever_the_body() {
        let body = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32001,"message":"refused"}}"#;
        for status in ["401 Unauthorized", "403 Forbidden"] {
            let dir = tempfile::tempdir().unwrap();
            let ledger = ledger(dir.path());
            let client = token_file_client(dir.path(), "synthetic-refused\n")
                .with_ledger(Some(ledger.clone()));
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url: Arc<str> = format!("http://{}/mcp", listener.local_addr().unwrap()).into();
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let (_, posted) = exchange(
                serve_response(&listener, &reply),
                client.post_message(url, ping(), None, None, HashMap::new()),
            )
            .await;
            assert!(
                matches!(
                    &posted,
                    Ok(PostResponse::Json(ServerJsonRpcMessage::Error(_), _))
                ),
                "{status}"
            );
            assert_eq!(ledger.outcome(), Outcome::Refused, "{status}");
        }
    }

    // A fixed token (the SDK's `auth_token`) and a token file are both recorded as sent.
    // Mutation: drop the `fixed` argument in the POST path -> the first assertion goes RED.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_ledger_holds_the_token_each_request_sent_and_a_rotation_unbinds_it() {
        let accepted = "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n";
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger(dir.path());
        let key = crate::catalog_cache::DigestKey::open(&dir.path().join("cache")).unwrap();
        let client = BoundedHttpClient::new(None)
            .unwrap()
            .with_ledger(Some(ledger.clone()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url: Arc<str> = format!("http://{}/mcp", listener.local_addr().unwrap()).into();
        for _ in 0..2 {
            let (_, posted) = exchange(
                serve_response(&listener, accepted),
                client.post_message(
                    url.clone(),
                    ping(),
                    None,
                    Some("synthetic-fixed".into()),
                    HashMap::new(),
                ),
            )
            .await;
            posted.unwrap();
        }
        assert_eq!(
            ledger.outcome(),
            Outcome::Bound(key.digest("synthetic-fixed"))
        );

        let ledger = self::ledger(dir.path());
        let client =
            token_file_client(dir.path(), "synthetic-first\n").with_ledger(Some(ledger.clone()));
        let post = |client: &BoundedHttpClient| {
            let (url, client) = (url.clone(), client.clone());
            async move {
                client
                    .post_message(url, ping(), None, None, HashMap::new())
                    .await
                    .unwrap()
            }
        };
        exchange(serve_response(&listener, accepted), post(&client)).await;
        assert_eq!(
            ledger.outcome(),
            Outcome::Bound(key.digest("synthetic-first"))
        );
        std::fs::write(dir.path().join("token"), "synthetic-second\n").unwrap();
        exchange(serve_response(&listener, accepted), post(&client)).await;
        assert_eq!(ledger.outcome(), Outcome::Unbound);
    }

    // The 401 is a refusal even when the helper cannot refresh after it and the request fails.
    // Mutation: record the reply of the retry only, in `send` -> RED.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_refusal_is_recorded_when_the_helper_fails_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let recorded = ledger(dir.path());
        let helper = crate::helper_process::python_helper(
            dir.path(),
            "import sys\nfrom pathlib import Path\nran = Path(__file__).with_name('ran')\nif ran.exists():\n    sys.exit(1)\nran.write_text('')\nprint('synthetic-first')\n",
        );
        let client = BoundedHttpClient::new(Some(TokenSource::Command(TokenCommand::new(
            helper,
            Arc::default(),
        ))))
        .unwrap()
        .with_ledger(Some(recorded.clone()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url: Arc<str> = format!("http://{}/mcp", listener.local_addr().unwrap()).into();
        let (_, posted) = exchange(
            serve_response(
                &listener,
                "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n",
            ),
            client.post_message(url, ping(), None, None, HashMap::new()),
        )
        .await;
        let error = posted.err().unwrap().to_string();
        assert!(error.contains("credential helper exited with"), "{error}");
        assert_eq!(recorded.outcome(), Outcome::Refused);
    }

    // A token the SDK supplies is recorded on the SSE open and the session DELETE as it is on a
    // POST: by the digest it carried and by the status it was answered with.
    // Mutation: hand either request back to the SDK client when no token source is set -> RED.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_static_token_is_recorded_on_the_sse_open_and_the_delete() {
        let dir = tempfile::tempdir().unwrap();
        let key = crate::catalog_cache::DigestKey::open(&dir.path().join("cache")).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url: Arc<str> = format!("http://{}/mcp", listener.local_addr().unwrap()).into();
        let ok = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";

        let recorded = ledger(dir.path());
        let client = BoundedHttpClient::new(None)
            .unwrap()
            .with_ledger(Some(recorded.clone()));
        let events = sse_response("data: x\n\n");
        let (open, stream) = exchange(
            serve_response(&listener, &events),
            client.get_stream(
                url.clone(),
                None,
                None,
                Some("synthetic-a".into()),
                HashMap::new(),
            ),
        )
        .await;
        let _stream = stream.unwrap();
        assert!(
            open.contains("authorization: Bearer synthetic-a\r\n"),
            "{open}"
        );
        assert_eq!(
            recorded.outcome(),
            Outcome::Bound(key.digest("synthetic-a"))
        );
        let (_, deleted) = exchange(
            serve_response(&listener, ok),
            client.delete_session(
                url.clone(),
                "s".into(),
                Some("synthetic-b".into()),
                HashMap::new(),
            ),
        )
        .await;
        deleted.unwrap();
        assert_eq!(recorded.outcome(), Outcome::Unbound);

        let recorded = ledger(dir.path());
        let client = BoundedHttpClient::new(None)
            .unwrap()
            .with_ledger(Some(recorded.clone()));
        let (_, stream) = exchange(
            serve_response(
                &listener,
                "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n",
            ),
            client.get_stream(url, None, None, Some("synthetic-a".into()), HashMap::new()),
        )
        .await;
        assert!(stream.is_err());
        assert_eq!(recorded.outcome(), Outcome::Refused);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_reflected_token_is_redacted_from_response_diagnostics() {
        let dir = tempfile::tempdir().unwrap();
        let client = token_file_client(dir.path(), "reflect-secret-1234\n");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url: Arc<str> = format!("http://{}/mcp", listener.local_addr().unwrap()).into();
        // Each reply echoes the Authorization header it received.
        let serve = async {
            for index in 0..9 {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let (mut auth, mut length) = (String::new(), 0);
                loop {
                    let mut line = String::new();
                    socket.read_line(&mut line).await.unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    let lower = line.to_ascii_lowercase();
                    if let Some(value) = lower.strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                    if lower.starts_with("authorization:") {
                        auth = line.split_once(':').unwrap().1.trim().to_owned();
                    }
                }
                let mut body = vec![0; length];
                tokio::io::AsyncReadExt::read_exact(&mut socket, &mut body)
                    .await
                    .unwrap();
                let reply = match index {
                    0 | 7 | 8 => {
                        let mut body = format!(r#"{{"detail":"rejected header {auth}"}}"#);
                        if index != 0 {
                            body = body.replace("reflect", r"\u0072eflect");
                        }
                        let status = if index == 8 {
                            "200 OK"
                        } else {
                            "400 Bad Request"
                        };
                        format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        )
                    }
                    1 => format!(
                        "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Bearer realm=\"{auth}\"\r\nContent-Length: 0\r\n\r\n"
                    ),
                    3 | 6 => format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain; x={auth}\r\nContent-Length: 0\r\n\r\n"
                    ),
                    4 | 5 => {
                        let mut data = json!({
                            "jsonrpc": "2.0", "id": 1,
                            "error": {
                                "code": -32000, "message": format!("bad {auth}"),
                                "data": [{"nested": {(auth.as_str()): "value"}}],
                            },
                        })
                        .to_string();
                        if index == 5 {
                            data = data
                                .replace("reflect", r"\u0072eflect")
                                .replace(r#""error""#, r#""\u0065rror""#);
                        }
                        sse_response(&format!("data: {data}\n\n"))
                    }
                    _ => {
                        let body = format!(
                            r#"{{"jsonrpc":"2.0","id":1,"error":{{"code":-32000,"message":"bad {auth}","data":{{"seen":"{auth}"}}}}}}"#
                        );
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        )
                    }
                };
                socket.write_all(reply.as_bytes()).await.unwrap();
            }
        };
        let send = async {
            let ping = || {
                ClientJsonRpcMessage::request(
                    ClientRequest::PingRequest(PingRequest::default()),
                    RequestId::Number(1),
                )
            };
            let mut outcomes = Vec::new();
            for index in 0..9 {
                if matches!(index, 5 | 6) {
                    let stream = client
                        .get_stream(url.clone(), None, None, None, HashMap::new())
                        .await;
                    outcomes.push(match stream {
                        Ok(mut stream) => stream.next().await.unwrap().unwrap().data.unwrap(),
                        Err(error) => format!("{error} | {error:?}"),
                    });
                    continue;
                }
                let outcome = client
                    .post_message(url.clone(), ping(), None, None, HashMap::new())
                    .await;
                outcomes.push(match outcome {
                    Ok(PostResponse::Json(message, _)) => serde_json::to_string(&message).unwrap(),
                    Ok(PostResponse::Sse(mut stream, _)) => {
                        stream.next().await.unwrap().unwrap().data.unwrap()
                    }
                    Ok(_) => panic!("unexpected response"),
                    Err(error) => format!("{error} | {error:?}"),
                });
            }
            outcomes
        };
        let ((), outcomes) = exchange(serve, send).await;
        for outcome in &outcomes[4..=5] {
            let reply: serde_json::Value = serde_json::from_str(outcome).unwrap();
            assert_eq!(reply["error"]["message"], "bad Bearer [redacted]");
            assert_eq!(
                reply["error"]["data"],
                json!([{"nested": {"Bearer [redacted]": "value"}}])
            );
        }
        for outcome in &outcomes {
            assert!(!outcome.contains("secret-1234"), "{outcome}");
            assert!(outcome.contains("[redacted]"), "{outcome}");
        }
        assert!(outcomes[7].contains("HTTP 400"));
        assert!(outcomes[8].contains("invalid JSON-RPC response"));
        for index in [0, 7, 8] {
            assert!(!outcomes[index].contains("rejected header"));
        }
    }

    #[test]
    fn preview_redacts_before_cutting() {
        let secret: Secret = Some(Zeroizing::new("cut-secret-9876".to_owned()));
        // The token starts 4 bytes before the 256-byte cut: cutting first would show its prefix.
        let body = format!("{}{}tail", "x".repeat(252), "cut-secret-9876");
        let shown = preview(body.as_bytes(), &secret);
        assert!(!shown.contains("cut-"), "{shown}");
        assert_eq!(shown, REDACTED);
        assert_eq!(preview(body.as_bytes(), &None), &body[..256]);
        let escaped = br#"{"detail":"cut-\u0073ecret-9876"}"#;
        assert_eq!(preview(escaped, &secret), REDACTED);
        assert_eq!(preview(escaped, &None).as_bytes(), escaped);
    }

    #[test]
    fn scrub_error_redacts_text_and_keeps_the_envelope() {
        // A numeric token that also equals the id and the code.
        let secret: Secret = Some(Zeroizing::new("4242".to_owned()));
        let mut message: ServerJsonRpcMessage = serde_json::from_str(
            r#"{"jsonrpc":"2.0","id":4242,"error":{"code":4242,"message":"bad 4242","data":{"seen 4242":["x 4242"],"count":4242}}}"#,
        )
        .unwrap();
        assert!(scrub_error(&mut message, &secret));
        let ServerJsonRpcMessage::Error(error) = message else {
            panic!("an error stays an error");
        };
        assert_eq!(error.id, Some(RequestId::Number(4242)));
        assert_eq!(error.error.code.0, 4242);
        assert_eq!(error.error.message, "bad [redacted]");
        assert_eq!(
            error.error.data,
            Some(json!({"seen [redacted]": ["x [redacted]"], "count": 4242}))
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_successful_sse_result_containing_the_token_arrives_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let client = token_file_client(dir.path(), "4242\n");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url: Arc<str> = format!("http://{}/mcp", listener.local_addr().unwrap()).into();
        let event = r#"{"jsonrpc":"2.0","id":4242,"result":{"content":[{"type":"text","text":"order 4242 shipped"}]}}"#;
        let reply = sse_response(&format!("data: {event}\n\n"));
        let serve = serve_response(&listener, &reply);
        let send = async {
            let ping = ClientJsonRpcMessage::request(
                ClientRequest::PingRequest(PingRequest::default()),
                RequestId::Number(4242),
            );
            let Ok(PostResponse::Sse(mut stream, _)) = client
                .post_message(url.clone(), ping, None, None, HashMap::new())
                .await
            else {
                panic!("expected an SSE response");
            };
            stream.next().await.unwrap().unwrap().data.unwrap()
        };
        let (_, data) = exchange(serve, send).await;
        assert_eq!(data, event);
    }
}
