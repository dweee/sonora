//! The sign-in on Qobuz's own page, which opens in the listener's browser. Qobuz sends the
//! browser back to a listener on this computer with a one-time code, which [`crate::api`] trades
//! for the account's token, so Sonora never sees the password.

use std::time::Duration;

use anyhow::{Context as _, Result, anyhow};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::Url;
use ring::rand::{SecureRandom as _, SystemRandom};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;

const PAGE: &str = "https://www.qobuz.com/signin/oauth";

/// What Qobuz calls the one-time code. Its web player reads the first name, and the second is
/// what the endpoint that redeems the code takes it as.
const CODES: [&str; 2] = ["code_autorisation", "code"];

/// How long one connection may take to send its request and to take the answer. A browser opens
/// connections ahead of time and may leave them silent.
const VISIT: Duration = Duration::from_secs(15);
/// How many connections are read at once, so a program that keeps opening them cannot use up the
/// app's own.
const VISITS: usize = 32;
/// The most of a request that is read. Browsers send this computer's cookies along, which other
/// programs may have left plenty of.
const REQUEST: u64 = 64 * 1024;

/// A sign-in waiting for the browser to come back. Dropping it closes the port.
pub(crate) struct Callback {
    listener: TcpListener,
    port: u16,
    /// The path only this sign-in's page was given, so nothing else that finds the port can hand
    /// in a code of its own.
    path: String,
}

/// The browser back from Qobuz, still waiting for its page.
pub(crate) struct Visitor {
    pub code: String,
    socket: TcpStream,
}

impl Callback {
    /// Starts listening on a free port, which only programs on this computer can reach.
    pub async fn listen() -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .context("cannot listen for the qobuz sign-in")?;
        let port = listener.local_addr()?.port();
        let mut path = [0; 32];
        SystemRandom::new()
            .fill(&mut path)
            .map_err(|_| anyhow!("cannot generate the qobuz sign-in's address"))?;
        Ok(Self {
            listener,
            port,
            path: format!("/{}", URL_SAFE_NO_PAD.encode(path)),
        })
    }

    /// The page to sign in on, as the application `app_id`. It sends the browser back to the very
    /// address that is listened on, since the name `localhost` may lead to another one.
    pub fn page(&self, app_id: &str) -> Result<String> {
        let back = format!("http://127.0.0.1:{}{}", self.port, self.path);
        let page = Url::parse_with_params(PAGE, [("ext_app_id", app_id), ("redirect_url", &back)])?;
        Ok(page.into())
    }

    /// Waits for the browser to come back with the code. Every connection is read on its own, so
    /// a silent one does not hold up the one that carries it.
    pub async fn visitor(self) -> Result<Visitor> {
        let mut visits = JoinSet::new();
        loop {
            tokio::select! {
                accepted = self.listener.accept(), if visits.len() < VISITS => {
                    let (socket, _) = accepted.context("cannot accept the qobuz sign-in")?;
                    visits.spawn(visit(socket, self.path.clone()));
                }
                Some(visit) = visits.join_next() => {
                    if let Ok(Some(visitor)) = visit {
                        return visitor;
                    }
                }
            }
        }
    }
}

impl Visitor {
    /// Answers the browser with `message`, or with a refusal when the sign-in failed after all.
    pub async fn answer(mut self, message: Option<&str>) {
        let status = match message {
            Some(_) => "200 OK",
            None => "400 Bad Request",
        };
        respond(&mut self.socket, status, message.unwrap_or_default()).await;
    }
}

/// Reads one request. `None` for anything but the browser coming back from this sign-in's page.
async fn visit(socket: TcpStream, path: String) -> Option<Result<Visitor>> {
    let mut reader = BufReader::new(socket);
    let target = tokio::time::timeout(VISIT, target(&mut reader))
        .await
        .ok()??;
    let mut socket = reader.into_inner();
    match code(&target, &path) {
        Some(Some(code)) => Some(Ok(Visitor { code, socket })),
        Some(None) => {
            respond(&mut socket, "400 Bad Request", "").await;
            Some(Err(anyhow!("qobuz sent the browser back without a code")))
        }
        None => {
            respond(&mut socket, "404 Not Found", "").await;
            None
        }
    }
}

/// What a `GET` asks for. The headers are read to their end, since closing a socket that still
/// holds some makes the browser drop the answer.
async fn target(reader: &mut BufReader<TcpStream>) -> Option<String> {
    let mut lines = reader.take(REQUEST).lines();
    let request = lines.next_line().await.ok()??;
    while lines
        .next_line()
        .await
        .ok()?
        .is_some_and(|line| !line.is_empty())
    {}
    let mut parts = request.split_ascii_whitespace();
    (parts.next()? == "GET").then(|| parts.next().map(str::to_owned))?
}

/// The code `target` brings back to `path`: `None` when it is for another path, `Some(None)` when
/// it carries no code.
fn code(target: &str, path: &str) -> Option<Option<String>> {
    let url = Url::parse("http://127.0.0.1").ok()?.join(target).ok()?;
    (url.path() == path).then(|| {
        url.query_pairs()
            .find(|(name, code)| CODES.contains(&name.as_ref()) && !code.is_empty())
            .map(|(_, code)| code.into_owned())
    })
}

async fn respond(socket: &mut TcpStream, status: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nConnection: close\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    // the sign-in stands whether or not the browser takes its page
    tokio::time::timeout(VISIT, socket.write_all(response.as_bytes()))
        .await
        .ok();
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn send(port: u16, request: &str) -> String {
        let mut socket = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        socket.write_all(request.as_bytes()).await.unwrap();
        let mut answer = String::new();
        socket.read_to_string(&mut answer).await.unwrap();
        answer
    }

    #[test]
    fn a_code_counts_only_on_its_own_path() {
        assert_eq!(
            code("/nonce?code_autorisation=a%2Bb", "/nonce"),
            Some(Some("a+b".to_owned()))
        );
        assert_eq!(code("/nonce?code=c", "/nonce"), Some(Some("c".to_owned())));
        assert_eq!(code("/nonce?code_autorisation=", "/nonce"), Some(None));
        assert_eq!(code("/nonce", "/nonce"), Some(None));
        assert_eq!(code("/?code_autorisation=a", "/nonce"), None);
        assert_eq!(code("/other?code_autorisation=a", "/nonce"), None);
        assert_eq!(code("//nonce?code_autorisation=a", "/nonce"), None);
    }

    #[tokio::test]
    async fn the_page_names_the_way_back() {
        let callback = Callback::listen().await.unwrap();
        let page = Url::parse(&callback.page("123").unwrap()).unwrap();
        assert_eq!(page.host_str(), Some("www.qobuz.com"));
        let fields: Vec<_> = page.query_pairs().into_owned().collect();
        assert_eq!(fields[0], ("ext_app_id".to_owned(), "123".to_owned()));
        assert_eq!(
            fields[1],
            (
                "redirect_url".to_owned(),
                format!("http://127.0.0.1:{}{}", callback.port, callback.path)
            )
        );
        let other = Callback::listen().await.unwrap();
        assert_ne!(callback.path, other.path);
    }

    /// A silent connection, a stray request and a code on the wrong path all come first, and the
    /// browser's own request still gets through and is answered.
    #[tokio::test]
    async fn only_the_browser_that_was_sent_ends_the_wait() {
        let callback = Callback::listen().await.unwrap();
        let (port, path) = (callback.port, callback.path.clone());
        let waiting = tokio::spawn(callback.visitor());

        let _silent = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let stray = send(port, "GET /favicon.ico HTTP/1.1\r\nHost: x\r\n\r\n").await;
        assert!(stray.starts_with("HTTP/1.1 404 "));
        let forged = "GET /?code_autorisation=forged HTTP/1.1\r\nHost: x\r\n\r\n";
        assert!(send(port, forged).await.starts_with("HTTP/1.1 404 "));
        let posted = format!("POST {path}?code=posted HTTP/1.1\r\nHost: x\r\n\r\n");
        assert!(send(port, &posted).await.is_empty());

        let browser = tokio::spawn(async move {
            let request = format!(
                "GET {path}?code_autorisation=real HTTP/1.1\r\nHost: x\r\nCookie: a=b\r\n\r\n"
            );
            send(port, &request).await
        });
        let visitor = waiting.await.unwrap().unwrap();
        assert_eq!(visitor.code, "real");
        visitor.answer(Some("signed in")).await;
        let answer = browser.await.unwrap();
        assert!(answer.starts_with("HTTP/1.1 200 "));
        assert!(answer.ends_with("signed in"));
    }

    #[tokio::test]
    async fn coming_back_without_a_code_ends_the_sign_in() {
        let callback = Callback::listen().await.unwrap();
        let (port, path) = (callback.port, callback.path.clone());
        let waiting = tokio::spawn(callback.visitor());
        let answer = send(port, &format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n")).await;
        assert!(answer.starts_with("HTTP/1.1 400 "));
        assert!(waiting.await.unwrap().is_err());
    }
}
