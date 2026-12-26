//! The web page, served on this computer only.
//!
//! `open` passes the browser a code that works once, within a minute. The page exchanges it
//! for a token, which it sends with every request. So other users of this computer and
//! other web pages cannot use the page, even if they see its address.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use axum::extract::{Request as HttpRequest, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use tokio::net::TcpListener;

use crate::control::{Answer, Request, random_token};
use crate::run::Commands;

const CODE_LIFETIME: Duration = Duration::from_secs(60);

/// Who may use the page.
pub struct Access {
    /// Host and port.
    address: String,
    codes: Mutex<Vec<(String, Instant)>>,
    tokens: Mutex<HashSet<String>>,
}

impl Access {
    pub fn new(port: u16) -> Self {
        Self {
            address: format!("127.0.0.1:{port}"),
            codes: Mutex::default(),
            tokens: Mutex::default(),
        }
    }

    /// An address that opens the page once.
    pub fn link(&self) -> Result<String> {
        let code = random_token()?;
        let mut codes = self.codes.lock().unwrap_or_else(|e| e.into_inner());
        codes.retain(|(_, made)| made.elapsed() < CODE_LIFETIME);
        codes.push((code.clone(), Instant::now()));
        // Browsers do not send the part after `#`.
        Ok(format!("http://{}/#{code}", self.address))
    }

    fn log_in(&self, code: &str) -> Option<String> {
        let mut codes = self.codes.lock().unwrap_or_else(|e| e.into_inner());
        let at = codes.iter().position(|(known, _)| known == code)?;
        let (_, made) = codes.swap_remove(at);
        if made.elapsed() >= CODE_LIFETIME {
            return None;
        }
        let token = random_token().ok()?;
        let mut tokens = self.tokens.lock().unwrap_or_else(|e| e.into_inner());
        tokens.insert(token.clone());
        Some(token)
    }

    fn is_allowed(&self, headers: &HeaderMap) -> bool {
        let token = headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok()?.strip_prefix("Bearer "));
        let tokens = self.tokens.lock().unwrap_or_else(|e| e.into_inner());
        token.is_some_and(|token| tokens.contains(token))
    }
}

#[derive(Clone)]
struct Page {
    access: Arc<Access>,
    commands: Commands,
}

/// Serves the page until the program ends.
pub async fn serve(listener: TcpListener, access: Arc<Access>, commands: Commands) {
    // Fails only if the program ends.
    let _ = axum::serve(listener, router(access, commands)).await;
}

fn router(access: Arc<Access>, commands: Commands) -> Router {
    let file = |kind: &'static str, text: &'static str| {
        get(move || async move { ([(header::CONTENT_TYPE, kind)], text) })
    };
    let page = Page { access, commands };
    Router::new()
        .route(
            "/",
            file("text/html; charset=utf-8", include_str!("web/page.html")),
        )
        .route(
            "/page.js",
            file(
                "text/javascript; charset=utf-8",
                include_str!("web/page.js"),
            ),
        )
        .route(
            "/page.css",
            file("text/css; charset=utf-8", include_str!("web/page.css")),
        )
        .route("/login", post(log_in))
        .route("/ask", post(ask))
        .layer(from_fn_with_state(page.access.clone(), protect))
        .with_state(page)
}

/// Refuses requests for another host: a foreign web page may have pointed its own name here.
async fn protect(State(access): State<Arc<Access>>, request: HttpRequest, next: Next) -> Response {
    let host = request.headers().get(header::HOST);
    if host.is_none_or(|host| host.as_bytes() != access.address.as_bytes()) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut response = next.run(request).await;
    let headers = [
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; \
             base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
        ),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::CACHE_CONTROL, "no-store"),
    ];
    for (name, value) in headers {
        let value = HeaderValue::from_static(value);
        response.headers_mut().insert(name, value);
    }
    response
}

async fn log_in(State(page): State<Page>, code: String) -> Response {
    match page.access.log_in(&code) {
        Some(token) => token.into_response(),
        None => StatusCode::UNAUTHORIZED.into_response(),
    }
}

async fn ask(
    State(page): State<Page>,
    headers: HeaderMap,
    Json(request): Json<Request>,
) -> Response {
    if !page.access.is_allowed(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let answer = match request {
        Request::Quit | Request::Open | Request::ToBackground => {
            Answer::Error("not available here".into())
        }
        request => page.commands.carry_out(request).await,
    };
    Json(answer).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn send(port: u16, what: &str, host: &str, token: &str, body: &str) -> String {
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let request = format!(
            "{what} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {token}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n\
             {body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.unwrap();
        answer
    }

    #[tokio::test]
    async fn only_the_opened_page_is_answered() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let access = Arc::new(Access::new(port));
        tokio::spawn(serve(listener, access.clone(), Commands::for_tests()));
        let host = format!("127.0.0.1:{port}");
        let is = |answer: &str, status: u16| answer.starts_with(&format!("HTTP/1.1 {status} "));

        let page = send(port, "GET /", &host, "", "").await;
        assert!(is(&page, 200) && page.contains("default-src 'none'"));
        for foreign in ["localhost", "example.com", &format!("example.com:{port}")] {
            assert!(is(&send(port, "GET /", foreign, "", "").await, 403));
        }

        let ask = "\"Status\"";
        assert!(is(&send(port, "POST /ask", &host, "", ask).await, 401));
        assert!(is(
            &send(port, "POST /login", &host, "", "guess").await,
            401
        ));

        let link = access.link().unwrap();
        let code = link.split_once('#').unwrap().1;
        let answer = send(port, "POST /login", &host, "", code).await;
        assert!(is(&answer, 200));
        let token = answer.rsplit("\r\n").next().unwrap().to_owned();
        // The code works once.
        assert!(is(&send(port, "POST /login", &host, "", code).await, 401));

        let answer = send(port, "POST /ask", &host, &token, ask).await;
        assert!(
            is(&answer, 200) && answer.contains("is_syncing"),
            "{answer}"
        );
        let answer = send(port, "POST /ask", &host, &token, "\"Quit\"").await;
        assert!(answer.contains("not available"));
        assert!(is(
            &send(port, "POST /ask", "localhost", &token, ask).await,
            403
        ));
    }
}
