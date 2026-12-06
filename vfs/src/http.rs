// Modified in mcpmount, a project based on openai/mcpfs.
use std::collections::HashMap;
use std::future::ready;
use std::io;
use std::sync::Arc;

use futures::StreamExt;
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderName, HeaderValue, WWW_AUTHENTICATE};
use reqwest::{RequestBuilder, Response, StatusCode};
use rmcp::model::{ClientJsonRpcMessage, ClientRequest, ErrorData, ServerJsonRpcMessage};
use rmcp::transport::common::client_side_sse::{BoxedSseResponse, ExponentialBackoff};
use rmcp::transport::common::http_header::{
    EVENT_STREAM_MIME_TYPE, HEADER_LAST_EVENT_ID, HEADER_SESSION_ID, JSON_MIME_TYPE,
};
use rmcp::transport::streamable_http_client::{
    AuthRequiredError, InsufficientScopeError, StreamableHttpClient, StreamableHttpError,
    StreamableHttpPostResponse, StreamableHttpResponseLimits,
};
use sse_stream::SseStream;

use crate::catalog_result::{CatalogRequests, RawMessage};
use crate::credential::TokenCommand;

// Match the SDK's stdio frame and SSE event limits.
pub(crate) const MAX_BODY: usize = 16 * 1024 * 1024;

type HttpError = StreamableHttpError<reqwest::Error>;
type PostResponse = StreamableHttpPostResponse;

/// The SDK's reqwest backend buffers entire non-SSE POST responses before decoding.
/// Keep the SDK transport worker and bound POST reads here.
#[derive(Clone)]
pub(crate) struct BoundedHttpClient {
    client: reqwest::Client,
    catalog: Arc<CatalogRequests>,
    token_command: Option<Arc<TokenCommand>>,
}

impl BoundedHttpClient {
    pub(crate) fn new(token_command: Option<TokenCommand>) -> Result<Self, reqwest::Error> {
        Ok(Self {
            client: reqwest::Client::builder()
                // Match the SDK's defaults. Redirects can disclose caller-supplied headers.
                .pool_max_idle_per_host(0)
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            catalog: Arc::default(),
            token_command: token_command.map(Arc::new),
        })
    }

    async fn send(&self, request: RequestBuilder) -> Result<Response, HttpError> {
        let Some(command) = &self.token_command else {
            return Ok(request.send().await?);
        };
        let retry = request.try_clone().ok_or_else(|| {
            HttpError::Io(io::Error::other("could not prepare retryable HTTP request"))
        })?;
        let credential_error = |error| HttpError::Io(io::Error::other(format!("{error:#}")));
        let token = command.token().await.map_err(credential_error)?;
        let response = request.bearer_auth(&*token).send().await?;
        if response.status() != StatusCode::UNAUTHORIZED {
            return Ok(response);
        }
        drop(response);
        // A 401 rejects the request before execution. Preserve the request and
        // session IDs and retry once, including for tools/call.
        let token = command
            .after_rejection(&token)
            .await
            .map_err(credential_error)?;
        Ok(retry.bearer_auth(&*token).send().await?)
    }

    fn decode(&self, body: &[u8]) -> serde_json::Result<ServerJsonRpcMessage> {
        if self.catalog.pending() {
            self.catalog.decode(serde_json::from_slice(body)?)
        } else {
            serde_json::from_slice(body)
        }
    }

    fn prepare_sse(&self, stream: BoxedSseResponse) -> BoxedSseResponse {
        const MIN_RETRY_MS: u64 = ExponentialBackoff::DEFAULT_DURATION.as_millis() as u64;
        let catalog = self.catalog.clone();
        stream
            .map(move |event| {
                event.map(|mut event| {
                    // The SDK keeps the last server retry interval across reconnects.
                    event.retry = event.retry.map(|retry| retry.max(MIN_RETRY_MS));
                    if matches!(event.event.as_deref(), None | Some("") | Some("message"))
                        && catalog.pending()
                        && let Some(data) = &mut event.data
                        && let Ok(mut message) = serde_json::from_str::<RawMessage>(data)
                        && catalog.preserve(&mut message)
                    {
                        *data = serde_json::to_string(&message).expect("serializing a JSON result");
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
        if self.token_command.is_none() {
            let stream = self
                .client
                .get_stream_with_max_sse_event_size(
                    uri,
                    session_id,
                    last_event_id,
                    auth_token,
                    headers,
                    max_event_size,
                )
                .await?;
            return Ok(self.prepare_sse(stream));
        }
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
        let response = self.send(custom_headers(request, headers)?).await?;
        if response.status() == StatusCode::METHOD_NOT_ALLOWED {
            return Err(HttpError::ServerDoesNotSupportSse);
        }
        if response.status() == StatusCode::NOT_FOUND && session_id.is_some() {
            return Err(HttpError::SessionExpired);
        }
        // The helper already retried after refreshing. Keep a second 401 retryable
        // so the SSE worker can reconnect with backoff.
        if response.status() != StatusCode::UNAUTHORIZED {
            check_auth_challenge(&response)?;
        }
        let response = response.error_for_status()?;
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned());
        if !content_type.as_deref().is_some_and(|ty| {
            has_media_type(ty, EVENT_STREAM_MIME_TYPE) || has_media_type(ty, JSON_MIME_TYPE)
        }) {
            return Err(HttpError::UnexpectedContentType(content_type));
        }
        let stream = bounded_sse(response, max_event_size);
        Ok(self.prepare_sse(stream))
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        auth_token: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), HttpError> {
        if self.token_command.is_none() {
            return self
                .client
                .delete_session(uri, session_id, auth_token, headers)
                .await;
        }
        let request = self
            .client
            .delete(uri.as_ref())
            .header(HEADER_SESSION_ID, session_id.as_ref());
        let response = self.send(custom_headers(request, headers)?).await?;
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
        let mut request = self
            .client
            .post(uri.as_ref())
            .header(ACCEPT, [EVENT_STREAM_MIME_TYPE, JSON_MIME_TYPE].join(", "));
        if let Some(token) = auth_token {
            request = request.bearer_auth(token);
        }
        request = custom_headers(request, headers)?;
        if let Some(session_id) = &session_id {
            request = request.header(HEADER_SESSION_ID, session_id.as_ref());
        }
        self.catalog.sent(&message);
        let response = self.send(request.json(&message)).await?;
        let status = response.status();
        check_auth_challenge(&response)?;

        let expects_reply = matches!(message, ClientJsonRpcMessage::Request(_));
        if matches!(status, StatusCode::ACCEPTED | StatusCode::NO_CONTENT)
            || (status.is_success() && !expects_reply && response.content_length() == Some(0))
        {
            return Ok(PostResponse::Accepted);
        }
        if status == StatusCode::NOT_FOUND && session_id.is_some() {
            return Err(HttpError::SessionExpired);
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
            let parsed = self.decode(&body);
            let diagnostic = || preview(&body[..body.len().min(error_limit)]);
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
            return match self.decode(&body) {
                Ok(message) => Ok(PostResponse::Json(message, response_session)),
                Err(_) if !expects_reply => Ok(PostResponse::Accepted),
                Err(error) => Err(HttpError::UnexpectedServerResponse(
                    format!("invalid JSON-RPC response: {error}: {}", preview(&body)).into(),
                )),
            };
        }
        if content_type
            .as_deref()
            .is_some_and(|ty| has_media_type(ty, EVENT_STREAM_MIME_TYPE))
        {
            return Ok(PostResponse::Sse(
                self.prepare_sse(bounded_sse(
                    response,
                    limits.max_sse_event_size.min(MAX_BODY),
                )),
                response_session,
            ));
        }
        Err(HttpError::UnexpectedContentType(content_type))
    }
}

fn custom_headers(
    mut request: RequestBuilder,
    headers: HashMap<HeaderName, HeaderValue>,
) -> Result<RequestBuilder, HttpError> {
    for (name, value) in headers {
        if matches!(name.as_str(), "accept" | "mcp-session-id" | "last-event-id") {
            return Err(HttpError::ReservedHeaderConflict(name.to_string()));
        }
        request = request.header(name, value);
    }
    Ok(request)
}

fn check_auth_challenge(response: &Response) -> Result<(), HttpError> {
    let status = response.status();
    if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
        && let Some(challenge) = response.headers().get(WWW_AUTHENTICATE)
    {
        let challenge = challenge.to_str().map_err(|_| {
            HttpError::UnexpectedServerResponse("invalid www-authenticate header value".into())
        })?;
        return Err(if status == StatusCode::UNAUTHORIZED {
            HttpError::AuthRequired(AuthRequiredError::new(challenge.to_owned()))
        } else {
            HttpError::InsufficientScope(InsufficientScopeError::new(
                challenge.to_owned(),
                required_scope(challenge),
            ))
        });
    }
    Ok(())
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

fn preview(body: &[u8]) -> std::borrow::Cow<'_, str> {
    if body.is_empty() {
        return "<empty>".into();
    }
    String::from_utf8_lossy(&body[..body.len().min(256)])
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

    use rmcp::model::{
        CustomRequest, DiscoverRequest, PingRequest, RequestId, ServerNotification, ServerResult,
    };
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
    use rmcp::transport::{StreamableHttpClientTransport, Transport};
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    use super::*;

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
        socket.write_all(response.as_bytes()).await.unwrap();
        headers
    }

    fn sse_response(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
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
        let client =
            BoundedHttpClient::new(Some(TokenCommand::new(helper, Arc::default()))).unwrap();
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
            serve_response(&listener, accepted).await;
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
        let helper_client =
            BoundedHttpClient::new(Some(TokenCommand::new(helper, Arc::default()))).unwrap();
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
}
