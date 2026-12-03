use crate::auth::{AuthCookies, CSRF_TOKEN_COOKIE_NAME};
use crate::config::{
    API_BASE_URL, API_MODE_CONCISE, API_MODE_COPILOT, API_REFERER, API_VERSION,
    ENDPOINT_AUTH_CSRF, ENDPOINT_AUTH_SESSION, ENDPOINT_RATE_LIMITS, ENDPOINT_SSE_ASK,
};
use crate::error::{Error, Result};
use crate::parse::extract_thread_uuid_or_slug;
use crate::rate_limit::RateLimits;
use crate::sse::SseStream;
use crate::types::{
    AskParams, AskPayload, FollowUpContext, SearchEvent, SearchMode, SearchRequest,
    SearchResponse, UploadFile,
};
use crate::upload::upload_files;
use futures_util::{Stream, StreamExt};
use rquest::{Client as HttpClient, cookie::Jar};
use rquest_util::Emulation;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

/// Default request timeout (30 seconds).
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Default timeout for long-running modes (Deep Research, Computer, Document
/// Review): 10 minutes. Deep Research can legitimately run for several minutes
/// before the stream completes, so the short default would abort it prematurely.
const DEFAULT_LONG_TIMEOUT: Duration = Duration::from_secs(600);

/// Prefix of the per-account session cookie Perplexity switched to.
const PPLX_SESSION_COOKIE_PREFIX: &str = "__Secure-pplx.session.";

/// Header naming the active account for the request.
///
/// Perplexity supports several signed-in accounts at once, one
/// `__Secure-pplx.session.<account-uuid>` cookie each. Without this header the
/// backend cannot tell which session to resolve and answers anonymously — a
/// silent downgrade, not an error.
const ACCOUNT_HEADER: &str = "x-pplx-account";

/// Extracts the account UUID from a per-account session cookie name.
fn account_id_from_cookie_name(name: &str) -> Option<&str> {
    name.strip_prefix(PPLX_SESSION_COOKIE_PREFIX).filter(|id| !id.is_empty())
}

/// Adds the active-account header to a request when one is configured.
pub(crate) fn with_account(
    request: rquest::RequestBuilder,
    account_id: Option<&str>,
) -> rquest::RequestBuilder {
    match account_id {
        Some(id) => request.header(ACCOUNT_HEADER, id),
        None => request,
    }
}

/// Builds a `Set-Cookie`-style string for the jar, honouring the cookie name
/// prefixes browsers enforce.
///
/// `__Secure-` requires the `Secure` attribute, `__Host-` additionally forbids
/// `Domain` and demands `Path=/`. Perplexity's current session cookie uses the
/// `__Secure-` prefix, so a plain `name=value; Domain=...; Path=/` string would
/// be rejected by a conforming cookie store and the request would go out
/// unauthenticated.
fn cookie_str(name: &str, value: &str) -> String {
    if name.starts_with("__Host-") {
        format!("{name}={value}; Path=/; Secure")
    } else {
        format!("{name}={value}; Domain=www.perplexity.ai; Path=/; Secure")
    }
}

fn is_thread_segment(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 512
        && value.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
        && !matches!(value, "." | "..")
}

fn research_read_error(error: Error, slug: Option<&str>, entry: Option<Uuid>) -> Error {
    if let Some(slug) = slug {
        Error::Custom(format!(
            "{error}. Existing Perplexity research: {API_BASE_URL}/search/{slug}. Open or read this thread; do not start a duplicate research request."
        ))
    } else if let Some(entry) = entry {
        Error::Custom(format!(
            "{error}. Perplexity already accepted the research (entry {entry}); check the existing research in Perplexity before starting another run."
        ))
    } else {
        error
    }
}

/// Builder for creating a configured [`Client`] instance.
pub struct ClientBuilder {
    cookies: Option<AuthCookies>,
    http_client: Option<HttpClient>,
    timeout: Duration,
    long_timeout: Duration,
}

impl ClientBuilder {
    /// Creates a new builder with default settings.
    pub fn new() -> Self {
        Self {
            cookies: None,
            http_client: None,
            timeout: DEFAULT_TIMEOUT,
            long_timeout: DEFAULT_LONG_TIMEOUT,
        }
    }

    /// Sets authentication cookies for the client.
    ///
    /// Required for enhanced features like file uploads and pro/reasoning modes.
    pub fn cookies(mut self, cookies: AuthCookies) -> Self {
        self.cookies = Some(cookies);
        self
    }

    /// Sets a custom HTTP client.
    ///
    /// Use this to provide a pre-configured rquest client with custom settings.
    pub fn http_client(mut self, client: HttpClient) -> Self {
        self.http_client = Some(client);
        self
    }

    /// Sets the request timeout for standard (fast) modes.
    ///
    /// Default is 30 seconds.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Sets the request timeout for long-running modes (Deep Research, Computer,
    /// Document Review).
    ///
    /// Default is 10 minutes. These modes can hold the connection open for
    /// minutes before the stream completes, so they use a separate, larger
    /// budget than [`timeout`](Self::timeout).
    pub fn long_timeout(mut self, long_timeout: Duration) -> Self {
        self.long_timeout = long_timeout;
        self
    }

    /// Builds the client and performs initial session warm-up.
    ///
    /// When authentication cookies are provided, the CSRF token is fetched
    /// dynamically from `/api/auth/csrf` before the session warm-up.
    pub async fn build(self) -> Result<Client> {
        let Self { cookies, http_client, timeout, long_timeout } = self;
        let has_cookies = cookies.is_some();

        // Name the account this session belongs to. Perplexity keeps one
        // `__Secure-pplx.session.<uuid>` cookie per signed-in account; without the
        // header the backend cannot pick one and answers anonymously instead of
        // failing, which reads as a valid but empty response.
        //
        // It has to travel per request: `default_headers` swaps out the whole
        // header map the emulation installed, and the resulting bare request is
        // rejected by the bot filter in front of the API.
        let account_id = if std::env::var("PERPLEXITY_NO_ACCOUNT_HEADER").is_ok() {
            None
        } else {
            std::env::var("PERPLEXITY_ACCOUNT_ID").ok().or_else(|| {
                cookies
                    .as_ref()
                    .and_then(|auth| account_id_from_cookie_name(auth.session_cookie_name()))
                    .map(|id| id.to_owned())
            })
        };
        if std::env::var("PERPLEXITY_DEBUG_COOKIES").is_ok() {
            eprintln!("[debug] account header: {account_id:?}");
        }

        let http = match http_client {
            Some(client) => {
                if cookies.is_some() {
                    return Err(Error::CustomClientWithCookies);
                }
                client
            }
            None => {
                let jar = Arc::new(Jar::default());
                let url = API_BASE_URL.parse().map_err(|_| Error::InvalidBaseUrl)?;

                if let Some(auth) = &cookies {
                    let (name, value) = auth.session_cookie_pair();
                    jar.add_cookie_str(&cookie_str(name, value), &url);
                    if std::env::var("PERPLEXITY_DEBUG_COOKIES").is_ok() {
                        use rquest::cookie::CookieStore;
                        let names: Vec<String> = jar
                            .cookies(&url)
                            .and_then(|h| h.to_str().ok().map(|s| s.to_owned()))
                            .unwrap_or_default()
                            .split(';')
                            .filter_map(|p| p.split('=').next().map(|n| n.trim().to_owned()))
                            .filter(|n| !n.is_empty())
                            .collect();
                        eprintln!("[debug] jar cookies for {url}: {names:?}");
                    }
                }

                let http = HttpClient::builder()
                    .emulation(Emulation::Chrome136)
                    .cookie_provider(jar.clone())
                    .build()
                    .map_err(Error::HttpClientInit)?;

                // `/api/auth/csrf` is a NextAuth leftover. Accounts on the newer
                // per-account cookie scheme no longer get a JSON body there, so
                // asking for one aborts startup for no gain.
                if cookies.is_some() && account_id.is_none() {
                    let csrf_token = Self::fetch_csrf_token(&http, timeout).await?;
                    jar.add_cookie_str(&cookie_str(CSRF_TOKEN_COOKIE_NAME, &csrf_token), &url);
                }

                http
            }
        };

        let session_fut = with_account(
            http.get(format!("{}{}", API_BASE_URL, ENDPOINT_AUTH_SESSION)),
            account_id.as_deref(),
        )
        .send();
        let warmup = tokio::time::timeout(timeout, session_fut)
            .await
            .map_err(|_| Error::Timeout(timeout))?
            .map_err(Error::SessionWarmup)?;

        if std::env::var("PERPLEXITY_DEBUG_COOKIES").is_ok() {
            let status = warmup.status();
            let set_cookie: Vec<String> = warmup
                .headers()
                .get_all("set-cookie")
                .iter()
                .filter_map(|v| v.to_str().ok())
                .filter_map(|s| s.split('=').next().map(|n| n.to_owned()))
                .collect();
            eprintln!(
                "[debug] warmup {ENDPOINT_AUTH_SESSION} -> {status}, set-cookie: {set_cookie:?}"
            );
        }

        Ok(Client {
            http,
            has_cookies,
            timeout,
            long_timeout,
            account_id,
            base_url: API_BASE_URL.into(),
        })
    }

    /// Fetches the CSRF token from `/api/auth/csrf`.
    async fn fetch_csrf_token(http: &HttpClient, timeout: Duration) -> Result<String> {
        let fut = http.get(format!("{}{}", API_BASE_URL, ENDPOINT_AUTH_CSRF)).send();
        let response = tokio::time::timeout(timeout, fut)
            .await
            .map_err(|_| Error::Timeout(timeout))?
            .map_err(Error::CsrfFetch)?;

        let body: serde_json::Value = response.json().await.map_err(Error::CsrfFetch)?;

        body.get("csrfToken")
            .and_then(|v| v.as_str())
            .map(|s| s.to_owned())
            .ok_or(Error::CsrfTokenMissing)
    }
}

impl Default for ClientBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Async client for interacting with the Perplexity AI Web API.
///
/// Create a client using [`Client::builder()`]:
///
/// ```no_run
/// # async fn example() -> perplexity_web_api::Result<()> {
/// let client = perplexity_web_api::Client::builder()
///     .build()
///     .await?;
///
/// let response = client.search(
///     perplexity_web_api::SearchRequest::new("What is Rust?")
/// ).await?;
///
/// if let Some(answer) = response.answer {
///     println!("{}", answer);
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct Client {
    http: HttpClient,
    has_cookies: bool,
    timeout: Duration,
    long_timeout: Duration,
    account_id: Option<String>,
    base_url: String,
}

impl Client {
    /// Creates a new [`ClientBuilder`] for configuring the client.
    pub fn builder() -> ClientBuilder {
        ClientBuilder::new()
    }

    /// Returns a reference to the underlying HTTP client.
    pub fn http(&self) -> &HttpClient {
        &self.http
    }

    /// Performs a search query and returns the complete response.
    ///
    /// Returns as soon as the provider delivers the complete result.
    /// For streaming responses, use [`search_stream`](Self::search_stream) instead.
    pub async fn search(&self, request: SearchRequest) -> Result<SearchResponse> {
        let mode = request.mode;
        let request_timeout = self.search_timeout(mode);
        let started = tokio::time::Instant::now();
        let mut stream: std::pin::Pin<Box<dyn Stream<Item = Result<SearchEvent>> + Send>> =
            Box::pin(self.search_stream(request).await?);
        let mut answer = None;
        let mut web_results = Vec::new();
        let mut follow_up = FollowUpContext::default();
        let mut raw = serde_json::Value::Null;
        let mut pending = false;
        let mut reconnectable = false;
        let mut reconnected = false;
        let mut thread_slug = None;
        loop {
            let event = match stream.next().await {
                Some(Ok(event)) => event,
                result => {
                    let error = match result {
                        Some(Err(Error::SearchRequest(e))) if e.is_timeout() => {
                            Some(Error::Timeout(request_timeout))
                        }
                        Some(Err(e)) => Some(e),
                        _ => None,
                    };
                    if mode == SearchMode::DeepResearch {
                        let time_left = request_timeout.saturating_sub(started.elapsed());
                        if pending
                            && reconnectable
                            && !reconnected
                            && !time_left.is_zero()
                            && (error.is_none()
                                || matches!(error, Some(Error::SearchRequest(_))))
                            && let Some(entry) = follow_up
                                .backend_uuid
                                .as_deref()
                                .and_then(|id| Uuid::parse_str(id).ok())
                        {
                            reconnected = true;
                            // Reattach to the accepted entry; never POST the original query twice.
                            stream = Box::pin(
                                self.reconnect_search(entry, time_left).await.map_err(
                                    |e| {
                                        research_read_error(
                                            e,
                                            thread_slug.as_deref(),
                                            Some(entry),
                                        )
                                    },
                                )?,
                            );
                            answer = None;
                            continue;
                        }
                        if pending || error.is_some() {
                            let entry = follow_up
                                .backend_uuid
                                .as_deref()
                                .and_then(|id| Uuid::parse_str(id).ok());
                            return Err(research_read_error(
                                error.unwrap_or(Error::UnexpectedEndOfStream),
                                thread_slug.as_deref(),
                                entry,
                            ));
                        }
                    }
                    if let Some(error) = error {
                        return Err(error);
                    }
                    break;
                }
            };
            let status = event.raw.get("status").and_then(|v| v.as_str());
            if status.is_some_and(|s| s.eq_ignore_ascii_case("failed"))
                || event.raw.get("error_code").is_some_and(|v| !v.is_null())
            {
                let code = event.raw.get("error_code").and_then(|v| v.as_str()).filter(|s| {
                    s.len() <= 80 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                });
                return Err(Error::Custom(format!(
                    "Perplexity rejected the request ({})",
                    code.unwrap_or("unknown provider error")
                )));
            }
            if let Some(text) = event.answer.filter(|s| !s.trim().is_empty()) {
                if text.trim() == "Sign up and repeat your request." {
                    return Err(Error::Custom("Perplexity treated the request as anonymous (signup required). For account access, refresh the Perplexity browser session.".into()));
                }
                answer = Some(text);
            }
            if !event.web_results.is_empty() {
                web_results = event.web_results;
            }
            if event.backend_uuid.is_some() {
                follow_up.backend_uuid = event.backend_uuid;
            }
            if !event.attachments.is_empty() {
                follow_up.attachments = event.attachments;
            }
            if let Some(flag) = event.raw.get("reconnectable").and_then(|v| v.as_bool()) {
                reconnectable = flag;
            }
            if let Some(slug) = event
                .raw
                .get("thread_url_slug")
                .and_then(|v| v.as_str())
                .filter(|s| is_thread_segment(s))
            {
                thread_slug = Some(slug.to_owned());
            }

            // `final: true` also appears on PENDING frames; it is not a completion signal.
            let completed = status.is_some_and(|s| s.eq_ignore_ascii_case("COMPLETED"));
            let final_message =
                event.raw.get("final_sse_message").and_then(|v| v.as_bool()) == Some(true);
            let text_completed =
                event.raw.get("text_completed").and_then(|v| v.as_bool()) == Some(true);
            if status.is_some() {
                pending = !completed;
            }
            let terminal = completed && (final_message || text_completed)
                || status.is_none() && final_message;
            raw = event.raw;
            if terminal {
                pending = false;
                break;
            }
        }
        if pending
            || (answer.is_none()
                && (mode == SearchMode::DeepResearch || web_results.is_empty()))
        {
            return Err(Error::UnexpectedEndOfStream);
        }
        Ok(SearchResponse { answer, web_results, follow_up, raw })
    }

    fn search_timeout(&self, mode: SearchMode) -> Duration {
        if mode.is_long_running() { self.long_timeout } else { self.timeout }
    }

    async fn reconnect_search(
        &self,
        entry: Uuid,
        timeout: Duration,
    ) -> Result<impl Stream<Item = Result<SearchEvent>>> {
        let response = with_account(
            self.http
                .post(format!("{}{}/reconnect/{}", self.base_url, ENDPOINT_SSE_ASK, entry)),
            self.account_id.as_deref(),
        )
        .header("Accept", "text/event-stream")
        .header("x-perplexity-request-reason", "reconnect-stream")
        .json(&serde_json::json!({"reconnectInitialSnapshot": true}))
        .timeout(timeout)
        .send()
        .await
        .map_err(Error::SearchRequest)?;
        if !response.status().is_success() {
            return Err(Error::Server {
                status: response.status().as_u16(),
                message: "Perplexity would not reopen the existing research stream".into(),
            });
        }
        Ok(SseStream::new(response.bytes_stream()))
    }

    /// Performs a search query and returns a stream of events.
    ///
    /// Each event contains partial or complete response data as it arrives.
    /// The stream ends when the server sends `event: end_of_stream`.
    pub async fn search_stream(
        &self,
        request: SearchRequest,
    ) -> Result<impl Stream<Item = Result<SearchEvent>>> {
        self.validate_request(&request)?;

        // Pre-flight quota check: Perplexity's SSE endpoint silently returns an
        // empty answer once a plan quota is exhausted, so proactively surface a
        // clear "out of limit" error for authenticated, metered modes.
        self.check_quota_for_mode(request.mode).await?;

        let file_refs: Vec<&UploadFile> = request.files.iter().collect();
        let mut attachments =
            upload_files(&self.http, &file_refs, self.timeout, self.account_id.as_deref())
                .await?;

        if let Some(ref follow_up) = request.follow_up {
            attachments.extend(follow_up.attachments.clone());
        }

        let mode_str = match request.mode {
            SearchMode::Auto => API_MODE_CONCISE,
            SearchMode::Pro
            | SearchMode::Reasoning
            | SearchMode::DeepResearch
            | SearchMode::Computer
            | SearchMode::Study
            | SearchMode::DocumentReview => API_MODE_COPILOT,
        };

        let model_pref = request
            .model_preference
            .map(|preference| preference.as_str())
            .unwrap_or_else(|| request.mode.default_preference());

        let sources_str: Vec<String> =
            request.sources.iter().map(|s| s.as_str().to_owned()).collect();

        let payload = AskPayload {
            query_str: &request.query,
            params: AskParams {
                attachments,
                frontend_context_uuid: Uuid::new_v4().to_string(),
                frontend_uuid: Uuid::new_v4().to_string(),
                is_incognito: request.incognito,
                language: &request.language,
                last_backend_uuid: request.follow_up.and_then(|f| f.backend_uuid),
                mode: mode_str,
                model_preference: model_pref,
                source: "default",
                sources: sources_str,
                query_source: request.mode.query_source(),
                use_schematized_api: false,
                send_back_text_in_streaming_api: true,
                version: API_VERSION,
            },
        };

        let request_timeout = self.search_timeout(request.mode);
        let response = with_account(
            self.http.post(format!("{}{}", self.base_url, ENDPOINT_SSE_ASK)),
            self.account_id.as_deref(),
        )
        .timeout(request_timeout)
        .json(&payload)
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                Error::Timeout(request_timeout)
            } else {
                Error::SearchRequest(e)
            }
        })?
        .error_for_status()
        .map_err(|e| Error::Server {
            status: e.status().map(|s| s.as_u16()).unwrap_or(0),
            message: e.to_string(),
        })?;

        Ok(SseStream::new(response.bytes_stream()))
    }

    /// Uploads multiple files in a single batch and returns their S3 object URLs.
    ///
    /// All files are registered with the backend in one request, then uploaded
    /// to S3 in parallel, and finally processed server-side.
    /// Requires authentication cookies.
    pub async fn upload_files(&self, files: &[&UploadFile]) -> Result<Vec<String>> {
        if !files.is_empty() && !self.has_cookies {
            return Err(Error::FileUploadRequiresAuth);
        }
        upload_files(&self.http, files, self.timeout, self.account_id.as_deref()).await
    }

    /// Fetches the current rate-limit / usage-quota status.
    ///
    /// Reads Perplexity's internal `/rest/rate-limit/all` endpoint (the same one
    /// the web UI uses to render usage counters). Requires authentication
    /// cookies; returns [`Error::RateLimitRequiresAuth`] otherwise.
    pub async fn rate_limits(&self) -> Result<RateLimits> {
        if !self.has_cookies {
            return Err(Error::RateLimitRequiresAuth);
        }

        let fut = with_account(
            self.http.get(format!("{}{}", API_BASE_URL, ENDPOINT_RATE_LIMITS)),
            self.account_id.as_deref(),
        )
        .send();
        let response = tokio::time::timeout(self.timeout, fut)
            .await
            .map_err(|_| Error::Timeout(self.timeout))?
            .map_err(Error::RateLimitFetch)?
            .error_for_status()
            .map_err(Error::RateLimitFetch)?;

        let limits: RateLimits = response.json().await.map_err(Error::RateLimitFetch)?;
        Ok(limits)
    }

    /// Verifies that the plan quota for `mode` is not exhausted.
    ///
    /// For authenticated, metered modes this fetches the current quota and
    /// returns [`Error::RateLimited`] when no queries remain, converting
    /// Perplexity's silent empty-answer behaviour into an actionable error.
    ///
    /// No-ops (returns `Ok`) for tokenless clients, for the free
    /// [`SearchMode::Auto`] path, or if the quota endpoint is unreachable — a
    /// transient failure to read quotas should not block an otherwise valid
    /// request.
    pub async fn check_quota_for_mode(&self, mode: SearchMode) -> Result<()> {
        if !self.has_cookies {
            return Ok(());
        }
        // Free/unmetered mode draws no plan quota.
        if RateLimits::default().quota_for_mode(mode).is_none() {
            return Ok(());
        }

        match self.rate_limits().await {
            Ok(limits) => {
                if let Some(status) = limits.quota_for_mode(mode)
                    && status.is_exhausted()
                {
                    return Err(Error::RateLimited {
                        feature: status.feature,
                        remaining: status.remaining,
                    });
                }
                Ok(())
            }
            // Don't fail an otherwise-valid request just because the quota probe
            // failed (network blip, endpoint change) — proceed with the request.
            Err(_) => Ok(()),
        }
    }

    /// Fetches existing thread / task details directly via API without generating a new search query.
    pub async fn read_thread(&self, uuid_or_slug: &str) -> Result<SearchResponse> {
        let clean_uuid = extract_thread_uuid_or_slug(uuid_or_slug);
        if !is_thread_segment(&clean_uuid) {
            return Err(Error::Custom(
                "Expected a Perplexity thread slug, UUID, or URL".into(),
            ));
        }
        let mut paths = ["thread", "threads/by_slug_or_id", "threads", "tasks/by_slug_or_id"];
        if uuid_or_slug.contains("/computer/tasks/") {
            paths.rotate_right(1);
        }
        for (i, path) in paths.iter().enumerate() {
            let response = with_account(
                self.http.get(format!("{}/rest/{}/{}", self.base_url, path, clean_uuid)),
                self.account_id.as_deref(),
            )
            .query(&[("version", API_VERSION), ("source", "default")])
            .header("Referer", API_REFERER)
            .header("Accept", "application/json, text/plain, */*")
            .header("x-perplexity-version", API_VERSION)
            .timeout(self.timeout)
            .send()
            .await
            .map_err(Error::SearchRequest)?;
            if response.headers().contains_key("cf-mitigated") {
                return Err(Error::Server { status: response.status().as_u16(), message: "Cloudflare challenged the Perplexity thread read; open the existing thread in the signed-in browser".into() });
            }
            let status = response.status();
            if status.is_success() {
                let thread = response.json().await.map_err(Error::SearchRequest)?;
                return crate::parse::parse_thread_response(&thread);
            }
            if !matches!(status.as_u16(), 404 | 405) || i + 1 == paths.len() {
                return Err(Error::Server {
                    status: status.as_u16(),
                    message: format!("GET /rest/{path} failed"),
                });
            }
        }
        Err(Error::Custom("Failed to fetch thread content via API".into()))
    }

    fn validate_request(&self, request: &SearchRequest) -> Result<()> {
        if !request.files.is_empty() && !self.has_cookies {
            return Err(Error::FileUploadRequiresAuth);
        }

        let needs_auth = request.sources.iter().any(|s| !s.is_public());
        if needs_auth && !self.has_cookies {
            return Err(Error::ConnectorRequiresAuth);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};

    fn fake_client() -> (Client, TcpListener) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = Client {
            http: HttpClient::builder().no_proxy().build().unwrap(),
            has_cookies: false,
            timeout: Duration::from_secs(2),
            long_timeout: Duration::from_secs(2),
            account_id: None,
            base_url: format!("http://{}", listener.local_addr().unwrap()),
        };
        (client, listener)
    }

    fn accept_request(listener: &TcpListener) -> (TcpStream, String, serde_json::Value) {
        let (socket, _) = listener.accept().unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut reader = BufReader::new(&socket);
        let mut route = String::new();
        reader.read_line(&mut route).unwrap();
        let mut length = 0;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line.trim().is_empty() {
                break;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                length = value.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        let body = serde_json::from_slice(&body).unwrap_or_default();
        (socket, route, body)
    }

    fn write_sse(socket: &mut TcpStream, body: &str, close: bool) {
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{body}\r\n", body.len()).unwrap();
        if close {
            socket.write_all(b"0\r\n\r\n").unwrap();
        }
    }

    #[tokio::test]
    async fn completed_research_returns_report_while_stream_stays_open() {
        let (client, listener) = fake_client();
        let (release, hold) = std::sync::mpsc::channel();
        let mock = std::thread::spawn(move || {
            let (mut socket, route, _) = accept_request(&listener);
            assert!(route.starts_with("POST /rest/sse/perplexity_ask "));
            write_sse(
                &mut socket,
                concat!(
                    "event: message\r\ndata: {\"status\":\"PENDING\",\"backend_uuid\":\"id\",\"blocks\":[{\"web_result_block\":{\"web_results\":[{\"name\":\"Reference\",\"url\":\"https://example.com\",\"snippet\":\"example\"}]}}]}\r\n\r\n",
                    ": still here\r\n\r\n",
                    "event: message\r\ndata: {\"status\":\"COMPLETED\",\"final_sse_message\":true,\"answer\":\"Full research report.\"}\r\n\r\n",
                ),
                false,
            );
            let _ = hold.recv_timeout(Duration::from_secs(2));
        });
        let result = tokio::time::timeout(
            Duration::from_millis(500),
            client.search(SearchRequest::new("fixture").mode(SearchMode::DeepResearch)),
        )
        .await;
        let _ = release.send(());
        mock.join().unwrap();
        let result =
            result.expect("COMPLETED must return without waiting for HTTP EOF").unwrap();
        assert_eq!(result.answer.as_deref(), Some("Full research report."));
        assert_eq!(result.follow_up.backend_uuid.as_deref(), Some("id"));
        assert_eq!(result.web_results[0].name, "Reference");
    }

    #[tokio::test]
    async fn signup_wall_is_not_a_successful_answer() {
        let (client, listener) = fake_client();
        let mock = std::thread::spawn(move || {
            let (mut socket, _, _) = accept_request(&listener);
            write_sse(
                &mut socket,
                concat!(
                    "event: message\r\ndata: {\"status\":\"COMPLETED\",\"answer\":\"Sign up and repeat your request.\"}\r\n\r\n",
                    "event: end_of_stream\r\ndata: {}\r\n\r\n",
                ),
                true,
            );
        });
        let result = client.search(SearchRequest::new("fixture")).await;
        mock.join().unwrap();
        assert!(result.unwrap_err().to_string().contains("anonymous"));
    }

    #[tokio::test]
    async fn accepts_current_snapshot_payload_with_markdown_chunks() {
        let (client, listener) = fake_client();
        let mock = std::thread::spawn(move || {
            let (mut socket, _, body) = accept_request(&listener);
            let explicit_snapshots = body["params"]["use_schematized_api"] == false
                && body["params"]["send_back_text_in_streaming_api"] == true;
            write_sse(
                &mut socket,
                concat!(
                    ": keepalive\n\n",
                    "event: message\ndata: {\"status\":\"COMPLETED\",\"text_completed\":true,\"blocks\":[{\"intended_usage\":\"ask_text\",\"markdown_block\":{\"progress\":\"DONE\",\"chunks\":[\"Full \",\"answer.\"],\"chunk_starting_offset\":0}}]}\n\n",
                ),
                true,
            );
            explicit_snapshots
        });
        let result = client.search(SearchRequest::new("fixture")).await;
        let explicit_snapshots = mock.join().unwrap();
        assert_eq!(result.unwrap().answer.as_deref(), Some("Full answer."));
        assert!(explicit_snapshots);
    }

    #[tokio::test]
    async fn research_timeout_covers_the_body_after_headers() {
        let (mut client, listener) = fake_client();
        client.long_timeout = Duration::from_millis(120);
        let (release, hold) = std::sync::mpsc::channel();
        let mock = std::thread::spawn(move || {
            let (mut socket, _, _) = accept_request(&listener);
            write_sse(&mut socket, ": ping\r\n\r\n", false);
            let _ = hold.recv_timeout(Duration::from_secs(2));
        });
        let response = tokio::time::timeout(
            Duration::from_secs(1),
            client.search(SearchRequest::new("fixture").mode(SearchMode::DeepResearch)),
        )
        .await;
        let _ = release.send(());
        mock.join().unwrap();
        assert!(
            matches!(response.unwrap(), Err(Error::Timeout(t)) if t == client.long_timeout)
        );
    }

    #[tokio::test]
    async fn detached_research_resumes_same_entry_without_resubmitting() {
        let (client, listener) = fake_client();
        let mock = std::thread::spawn(move || {
            let (mut socket, route, _) = accept_request(&listener);
            assert!(route.starts_with("POST /rest/sse/perplexity_ask "));
            write_sse(
                &mut socket,
                concat!(
                    "event: message\r\ndata: {\"status\":\"PENDING\",\"final\":true,\"reconnectable\":true,\"backend_uuid\":\"11111111-1111-4111-8111-111111111111\",\"answer\":\"Not the finished report\"}\r\n\r\n",
                    "event: end_of_stream\r\ndata: {}\r\n\r\n",
                ),
                true,
            );
            let (mut socket, route, body) = accept_request(&listener);
            assert!(route.starts_with(
                "POST /rest/sse/perplexity_ask/reconnect/11111111-1111-4111-8111-111111111111 "
            ));
            assert_eq!(body, serde_json::json!({"reconnectInitialSnapshot": true}));
            write_sse(
                &mut socket,
                "event: message\r\ndata: {\"status\":\"COMPLETED\",\"final_sse_message\":true,\"answer\":\"Recovered report\"}\r\n\r\n",
                true,
            );
        });
        let result = client
            .search(SearchRequest::new("fixture").mode(SearchMode::DeepResearch))
            .await
            .unwrap();
        mock.join().unwrap();
        assert_eq!(result.answer.as_deref(), Some("Recovered report"));
    }

    #[tokio::test]
    async fn reads_completed_thread_from_rest_without_new_search() {
        let (client, listener) = fake_client();
        let mock = std::thread::spawn(move || {
            let (mut socket, route, _) = accept_request(&listener);
            let body = serde_json::json!({"entries": [{"query_str":"Existing research",
                "status":"COMPLETED", "backend_uuid":"existing-entry", "text": serde_json::json!([
                    {"step_type":"FINAL", "content":{"answer":serde_json::json!({"answer":"Full saved report", "web_results":[{"name":"Citation", "url":"https://example.com", "snippet":"Evidence"}]}).to_string()}}
                ]).to_string()}]}).to_string();
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
            route
        });
        let result = client.read_thread("https://www.perplexity.ai/search/example-slug").await;
        let route = mock.join().unwrap();
        assert!(route.starts_with("GET /rest/thread/example-slug?"));
        let result = result.unwrap();
        assert!(result.answer.unwrap().contains("Full saved report"));
        assert_eq!(result.follow_up.backend_uuid.as_deref(), Some("existing-entry"));
        assert_eq!(result.web_results[0].name, "Citation");
    }

    #[test]
    fn derives_account_id_from_current_cookie_name() {
        assert_eq!(
            account_id_from_cookie_name("__Secure-pplx.session.account-123"),
            Some("account-123")
        );
        assert_eq!(account_id_from_cookie_name("__Secure-pplx.session."), None);
        assert_eq!(account_id_from_cookie_name("__Secure-next-auth.session-token"), None);
    }

    #[test]
    fn cookie_string_keeps_secure_prefix_valid() {
        assert_eq!(
            cookie_str("__Secure-pplx.session.account-123", "session-value"),
            "__Secure-pplx.session.account-123=session-value; Domain=www.perplexity.ai; Path=/; Secure"
        );
        assert_eq!(
            cookie_str("__Host-example", "session-value"),
            "__Host-example=session-value; Path=/; Secure"
        );
    }
}
