use std::time::Duration;

use http::Extensions;
use parking_lot::Mutex;
use reqwest::{
    header::{HeaderMap, RETRY_AFTER},
    Method, Request, Response, StatusCode, Url,
};
use reqwest_middleware::{Error, Middleware, Next};
use tokio::time::Instant;

#[derive(Debug)]
pub(super) struct SpotifyApiMiddleware {
    api_base_url: Url,
    retry_after_until: Mutex<Instant>,
    max_retries: usize,
}

impl SpotifyApiMiddleware {
    pub(super) fn new(api_base_url: &str, max_retries: usize) -> anyhow::Result<Self> {
        Ok(Self {
            api_base_url: Url::parse(api_base_url)?,
            retry_after_until: Mutex::new(Instant::now()),
            max_retries,
        })
    }

    async fn wait_for_retry_after(&self) {
        loop {
            let deadline = *self.retry_after_until.lock();
            let now = Instant::now();
            if deadline <= now {
                return;
            }

            tracing::debug!(
                wait_ms = (deadline - now).as_millis(),
                "Rescheduling Spotify Web API GET request after global rate limit"
            );
            // A concurrent 429 may extend the cooldown while this request sleeps.
            tokio::time::sleep_until(deadline).await;
        }
    }

    fn store_retry_after(&self, retry_after: Duration) {
        let deadline = Instant::now() + retry_after + Duration::from_secs(1);
        let mut current = self.retry_after_until.lock();
        *current = (*current).max(deadline);
    }

    fn is_api_request(&self, url: &Url) -> bool {
        let base_path = self.api_base_url.path().trim_end_matches('/');
        let request_path = url.path();

        url.scheme() == self.api_base_url.scheme()
            && url.host_str() == self.api_base_url.host_str()
            && url.port_or_known_default() == self.api_base_url.port_or_known_default()
            && (request_path == base_path
                || request_path
                    .strip_prefix(base_path)
                    .is_some_and(|suffix| suffix.starts_with('/')))
    }

    fn retry_after(headers: &HeaderMap) -> Option<Duration> {
        headers
            .get(RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok())
            .map(Duration::from_secs)
    }

    fn observe_rate_limit(&self, response: &Response, method: &Method, url: &Url) -> bool {
        if response.status() != StatusCode::TOO_MANY_REQUESTS {
            return false;
        }

        if let Some(retry_after) = Self::retry_after(response.headers()) {
            self.store_retry_after(retry_after);
            tracing::warn!(
                %method,
                %url,
                retry_after_secs = retry_after.as_secs(),
                "Spotify Web API rate limit encountered"
            );
            true
        } else {
            tracing::warn!(
                %method,
                %url,
                "Spotify Web API rate limit encountered without a valid Retry-After duration"
            );
            false
        }
    }

    async fn run_get_with_retries(
        &self,
        request: Request,
        extensions: &mut Extensions,
        next: Next<'_>,
    ) -> reqwest_middleware::Result<Response> {
        let url = request.url();

        for attempt in 0..=self.max_retries {
            self.wait_for_retry_after().await;
            if attempt > 0 {
                tracing::warn!(
                    %url,
                    retry = attempt,
                    max_retries = self.max_retries,
                    "Retrying rate-limited Spotify Web API GET request"
                );
            }
            let Some(request) = request.try_clone() else {
                return Err(Error::Middleware(anyhow::anyhow!(
                    "Spotify Web API GET request cannot be cloned for retry"
                )));
            };

            let response = next.clone().run(request, extensions).await?;
            if !self.observe_rate_limit(&response, &Method::GET, url) || attempt == self.max_retries
            {
                return Ok(response);
            }
        }

        unreachable!("GET retry loop always returns a response or error")
    }
}

#[async_trait::async_trait]
impl Middleware for SpotifyApiMiddleware {
    async fn handle(
        &self,
        request: Request,
        extensions: &mut Extensions,
        next: Next<'_>,
    ) -> reqwest_middleware::Result<Response> {
        if !self.is_api_request(request.url()) {
            return next.run(request, extensions).await;
        }

        let method = request.method().to_owned();
        let url = request.url().to_owned();

        tracing::info!(%method, %url, "Making a Spotify Web API request");
        if method == Method::GET {
            return self.run_get_with_retries(request, extensions, next).await;
        }

        let response = next.run(request, extensions).await?;
        self.observe_rate_limit(&response, &method, &url);
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::SpotifyApiMiddleware;
    use reqwest::{header::HeaderValue, StatusCode, Url};
    use reqwest_middleware::ClientBuilder;
    use std::{
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
        time::Duration,
    };
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, Request as MockRequest, Respond, ResponseTemplate,
    };

    #[derive(Clone)]
    struct RateLimitThenOk {
        calls: Arc<AtomicUsize>,
    }

    impl Respond for RateLimitThenOk {
        fn respond(&self, _request: &MockRequest) -> ResponseTemplate {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                ResponseTemplate::new(429).insert_header("retry-after", "0")
            } else {
                ResponseTemplate::new(200).set_body_string("ok")
            }
        }
    }

    fn middleware() -> SpotifyApiMiddleware {
        SpotifyApiMiddleware::new("https://api.spotify.com/v1", 2).unwrap()
    }

    #[test]
    fn limits_only_configured_api_base_url() {
        let middleware = middleware();

        assert!(middleware
            .is_api_request(&Url::parse("https://api.spotify.com/v1/artists/id").unwrap()));
        assert!(!middleware
            .is_api_request(&Url::parse("https://accounts.spotify.com/api/token").unwrap()));
        assert!(!middleware
            .is_api_request(&Url::parse("https://api.spotify.com/v10/artists/id").unwrap()));
    }

    #[test]
    fn parses_retry_after_seconds() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::RETRY_AFTER, HeaderValue::from_static("42"));

        assert_eq!(
            SpotifyApiMiddleware::retry_after(&headers),
            Some(Duration::from_secs(42))
        );

        headers.insert(
            reqwest::header::RETRY_AFTER,
            HeaderValue::from_static("invalid"),
        );
        assert_eq!(SpotifyApiMiddleware::retry_after(&headers), None);
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_get_observes_the_longest_cooldown() {
        let middleware = middleware();
        middleware.store_retry_after(Duration::from_secs(5));
        let mut waiting = std::pin::pin!(middleware.wait_for_retry_after());
        assert!(futures::poll!(&mut waiting).is_pending());

        middleware.store_retry_after(Duration::from_secs(10));
        middleware.store_retry_after(Duration::from_secs(2));
        tokio::time::advance(Duration::from_secs(10)).await;
        assert!(futures::poll!(&mut waiting).is_pending());
        // The deadline includes a one-second safety margin.
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(futures::poll!(&mut waiting).is_ready());
    }

    #[tokio::test]
    async fn retries_rate_limited_get() {
        let server = MockServer::start().await;
        let calls = Arc::new(AtomicUsize::new(0));
        Mock::given(method("GET"))
            .and(path("/v1/me"))
            .respond_with(RateLimitThenOk {
                calls: Arc::clone(&calls),
            })
            .mount(&server)
            .await;

        let client = ClientBuilder::new(reqwest::Client::new())
            .with(SpotifyApiMiddleware::new(&format!("{}/v1", server.uri()), 2).unwrap())
            .build();
        let response = client
            .get(format!("{}/v1/me", server.uri()))
            .send()
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.text().await.unwrap(), "ok");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn overlapping_gets_are_independent() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/me/tracks"))
            .respond_with(ResponseTemplate::new(200))
            .expect(2)
            .mount(&server)
            .await;

        let client = ClientBuilder::new(reqwest::Client::new())
            .with(SpotifyApiMiddleware::new(&format!("{}/v1", server.uri()), 2).unwrap())
            .build();
        let url = format!("{}/v1/me/tracks", server.uri());
        tokio::try_join!(client.get(&url).send(), client.get(&url).send()).unwrap();
    }

    #[tokio::test]
    async fn does_not_retry_mutation() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/playlists"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "30"))
            .expect(1)
            .mount(&server)
            .await;

        let client = ClientBuilder::new(reqwest::Client::new())
            .with(SpotifyApiMiddleware::new(&format!("{}/v1", server.uri()), 2).unwrap())
            .build();
        let response = client
            .post(format!("{}/v1/playlists", server.uri()))
            .send()
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    }
}
