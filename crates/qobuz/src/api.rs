//! Requests to Qobuz's `api.json/0.2`, the api its own players use: how each one carries the
//! account's token and the application id, how a stream request is signed, and how a refusal
//! is told apart from a missing item, a rate limit and a key Qobuz no longer takes.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, anyhow};
use md5::{Digest as _, Md5};
use reqwest::StatusCode;
use serde_json::Value;

use crate::app;
use crate::auth::{self, App, Credentials};

/// Where the api lives.
pub(crate) const BASE: &str = "https://www.qobuz.com/api.json/0.2/";

/// The most rows one page of a listing asks for, which is as many as Qobuz hands out at once.
pub(crate) const PAGE: usize = 500;

/// The most rows a listing reads before it stops, so a server repeating itself cannot keep a
/// library loading forever.
const MOST_ROWS: usize = 100_000;

/// How long after reading the web player's key again Sonora waits before it reads it once more,
/// so a key Qobuz refuses for another reason does not fetch the player on every request.
const ROTATION_PAUSE: Duration = Duration::from_secs(60);

/// How long one api request may take before it is given up on.
const TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT: Duration = Duration::from_secs(10);

/// Qobuz refused the account's token, so the listener has to sign in again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Expired;

/// Qobuz has no such item, or none it streams in full at the format asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Missing;

/// Qobuz refused the application id or the request's signature, which a fresh read of the web
/// player's key may fix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Unsigned;

/// Qobuz did not take the email and password typed at sign-in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WrongPassword;

/// Qobuz answered with a server error, which is Qobuz being down rather than anything wrong
/// with the request, so the app tries again later.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Down;

/// The page that sells a plan streaming full tracks, for a listener whose account has none.
pub(crate) const UPGRADE: &str = "https://www.qobuz.com/discover-offers";

/// The restriction Qobuz names when the account's plan streams no full tracks.
pub(crate) const NO_PLAN: &str = "UserUncredentialed";

/// The transport every Qobuz call goes through, shared by the catalog and the player.
pub(crate) struct Api {
    pub http: reqwest::Client,
    base: String,
    /// The application pair the session signs with, swapped when Qobuz stops taking it.
    app: Mutex<App>,
    /// When the key was last read from the web player, which paces reading it again.
    rotated: Mutex<Option<Instant>>,
    /// Held while the web player's key is read, so requests refused together wait for the one
    /// read and try the key it finds rather than each giving up or reading it again.
    rotating: tokio::sync::Mutex<()>,
    /// Where the web player is read from.
    player: String,
    /// A fresh application pair installed but not yet written back, which is written once a
    /// request has gone through with it.
    unsaved: AtomicBool,
    /// Whether Qobuz has refused the token, after which the session is dead.
    expired: AtomicBool,
    token: String,
    user_id: String,
    /// Whether a fresh application pair is written back to the stored sign-in. Only a session
    /// that was stored writes, so a session under test never touches the listener's files.
    persist: bool,
}

impl Api {
    pub fn new(http: reqwest::Client, credentials: Credentials, persist: bool) -> Self {
        Self::at(BASE, http, credentials, persist)
    }

    /// A transport against another address, for a stand-in server under test.
    pub fn at(base: &str, http: reqwest::Client, credentials: Credentials, persist: bool) -> Self {
        Self {
            http,
            base: base.to_owned(),
            app: Mutex::new(credentials.app),
            rotated: Mutex::new(None),
            rotating: tokio::sync::Mutex::new(()),
            player: app::PLAYER.to_owned(),
            unsaved: AtomicBool::new(false),
            expired: AtomicBool::new(false),
            token: credentials.token,
            user_id: credentials.user_id,
            persist,
        }
    }

    /// Reads the web player from another address, for a stand-in server under test.
    #[cfg(test)]
    pub fn player(mut self, player: &str) -> Self {
        self.player = player.to_owned();
        self
    }

    /// Whether Qobuz still takes the session's token, as far as any request has told.
    pub fn alive(&self) -> bool {
        !self.expired.load(Ordering::Relaxed)
    }

    pub fn user_id(&self) -> &str {
        &self.user_id
    }

    fn app(&self) -> App {
        lock(&self.app).clone()
    }

    /// What the session would store now, with whichever application pair it signs with.
    pub fn credentials(&self) -> Credentials {
        Credentials {
            app: self.app(),
            token: self.token.clone(),
            user_id: self.user_id.clone(),
        }
    }

    /// A read of `endpoint` with the account's token.
    pub async fn get(&self, endpoint: &str, query: &[(&str, String)]) -> Result<Value> {
        self.call(endpoint, Payload::Query(query)).await
    }

    /// A read of `endpoint` signed with the application's key, as a stream request has to be.
    pub async fn signed(&self, endpoint: &str, query: &[(&str, String)]) -> Result<Value> {
        self.call(endpoint, Payload::Signed(query)).await
    }

    /// A write to `endpoint`, its fields sent as a form.
    pub async fn post(&self, endpoint: &str, form: &[(&str, String)]) -> Result<Value> {
        self.call(endpoint, Payload::Form(form)).await
    }

    /// A write to `endpoint` with a JSON body.
    pub async fn post_json(&self, endpoint: &str, body: &Value) -> Result<Value> {
        self.call(endpoint, Payload::Json(body)).await
    }

    /// Sends one request, and once more with a fresh application pair when Qobuz refuses the
    /// one held and the web player has since moved on to another.
    async fn call(&self, endpoint: &str, payload: Payload<'_>) -> Result<Value> {
        let app = self.app();
        let answered = match self.send(endpoint, payload, &app).await {
            Err(error) if error.is::<Unsigned>() && self.rotate(&app).await => {
                let app = self.app();
                let retried = self.send(endpoint, payload, &app).await;
                if retried.is_ok() {
                    self.keep_app();
                }
                retried
            }
            answered => answered,
        };
        if answered.as_ref().is_err_and(|error| error.is::<Expired>()) {
            self.expired.store(true, Ordering::Relaxed);
        }
        answered
    }

    /// Writes a fresh application pair back once Qobuz has taken it, and only over this
    /// session's own sign-in, so a session the listener has since signed out of, or replaced
    /// with another sign-in, writes nothing back.
    fn keep_app(&self) {
        if !self.unsaved.swap(false, Ordering::Relaxed) || !self.persist {
            return;
        }
        if let Err(error) = auth::replace(&self.token, &self.credentials()) {
            log::warn!("qobuz: cannot keep the fresh application key: {error:#}");
        }
    }

    async fn send(&self, endpoint: &str, payload: Payload<'_>, app: &App) -> Result<Value> {
        let request = match payload {
            Payload::Query(fields) => self
                .request(reqwest::Method::GET, endpoint, app)
                .query(fields),
            Payload::Signed(fields) => {
                let stamp = now().to_string();
                let signature = signature(endpoint, fields, &stamp, &app.secret);
                self.request(reqwest::Method::GET, endpoint, app)
                    .query(fields)
                    .query(&[("request_ts", stamp), ("request_sig", signature)])
            }
            Payload::Form(fields) => self
                .request(reqwest::Method::POST, endpoint, app)
                .form(fields),
            Payload::Json(body) => self
                .request(reqwest::Method::POST, endpoint, app)
                .json(body),
        };
        answer(request.send().await).await
    }

    fn request(
        &self,
        method: reqwest::Method,
        endpoint: &str,
        app: &App,
    ) -> reqwest::RequestBuilder {
        let request = self
            .http
            .request(method, format!("{}{endpoint}", self.base))
            .timeout(TIMEOUT)
            .header("X-App-Id", &app.id);
        match self.token.is_empty() {
            true => request,
            false => request.header("X-User-Auth-Token", &self.token),
        }
    }

    /// Reads the web player's pair again after Qobuz refused `refused`, and says whether there
    /// is a different one to try. Another request may already have swapped it, which counts,
    /// and a request refused while the player is being read waits for that read.
    async fn rotate(&self, refused: &App) -> bool {
        let _rotating = self.rotating.lock().await;
        if self.app() != *refused {
            return true;
        }
        if lock(&self.rotated).is_some_and(|at| at.elapsed() < ROTATION_PAUSE) {
            return false;
        }
        log::info!("qobuz: the application key was refused, reading the web player's again");
        let read = app::discover(&music::tls::client(), &self.player).await;
        // Stamped only once the read has finished, so a request dropped part way through it
        // leaves the next one free to read the player again.
        *lock(&self.rotated) = Some(Instant::now());
        let fresh = match read {
            Ok(fresh) => fresh,
            Err(error) => {
                log::warn!("qobuz: cannot read the web player's key: {error:#}");
                return false;
            }
        };
        if fresh == *refused {
            return false;
        }
        *lock(&self.app) = fresh;
        self.unsaved.store(true, Ordering::Relaxed);
        true
    }

    /// Every row of a paged listing, `key` naming the listing in each answer, such as `tracks`
    /// in `{"tracks": {"items": [...], "total": 120}}`.
    pub async fn all(
        &self,
        endpoint: &str,
        key: &str,
        query: &[(&str, String)],
    ) -> Result<Vec<Value>> {
        Ok(self.listing(endpoint, key, query).await?.1)
    }

    /// Every row of a paged listing, with the first answer it came in, since an item's own page
    /// such as `album/get` carries the item beside its rows.
    pub async fn listing(
        &self,
        endpoint: &str,
        key: &str,
        query: &[(&str, String)],
    ) -> Result<(Value, Vec<Value>)> {
        let mut pager = Pager::default();
        let mut header = None;
        let mut rows = Vec::new();
        loop {
            let (answer, page) = self.page(endpoint, key, query, pager.offset).await?;
            let taken = pager.take(page);
            header.get_or_insert(answer);
            rows.extend(taken.items);
            if !taken.more {
                break;
            }
        }
        Ok((header.unwrap_or_default(), rows))
    }

    /// One page of a listing from row `offset` on, with the whole answer it came in, since an
    /// item's own page such as `playlist/get` carries the item beside its rows.
    pub async fn page(
        &self,
        endpoint: &str,
        key: &str,
        query: &[(&str, String)],
        offset: usize,
    ) -> Result<(Value, Rows)> {
        let mut query = query.to_vec();
        query.push(("limit", PAGE.to_string()));
        query.push(("offset", offset.to_string()));
        let answer = self.get(endpoint, &query).await?;
        let rows = Rows::of(&answer, key);
        Ok((answer, rows))
    }
}

/// The rows of one page and how many the whole listing holds, when Qobuz says.
pub(crate) struct Rows {
    pub items: Vec<Value>,
    pub total: Option<usize>,
}

impl Rows {
    fn of(answer: &Value, key: &str) -> Self {
        let listing = &answer[key];
        Self {
            items: listing["items"].as_array().cloned().unwrap_or_default(),
            total: listing["total"].as_u64().map(|total| total as usize),
        }
    }

    /// Whether another page follows this one, which started after `before` rows. Without a
    /// total a short page is the last.
    pub fn more(&self, before: usize) -> bool {
        match self.total {
            Some(total) => before + self.items.len() < total,
            None => self.items.len() >= PAGE,
        }
    }
}

/// Walks a paged listing a page at a time. It stops at the listing's total, at a short page
/// when there is no total, at a page that repeats the one before, as a server that ignores the
/// offset answers, and at `MOST_ROWS`.
#[derive(Default)]
pub(crate) struct Pager {
    /// How many rows were taken, which is the offset of the next page.
    pub offset: usize,
    /// The rows of the last page, which a repeated page holds again.
    last: Vec<Value>,
}

/// What [`Pager::take`] kept of one page.
pub(crate) struct Taken {
    pub items: Vec<Value>,
    pub total: Option<usize>,
    /// Whether to ask for the page after it.
    pub more: bool,
}

impl Pager {
    pub fn take(&mut self, page: Rows) -> Taken {
        if !page.items.is_empty() && page.items == self.last {
            log::warn!("qobuz: a listing repeated its page at row {}", self.offset);
            return Taken {
                items: Vec::new(),
                total: page.total,
                more: false,
            };
        }
        let more = !page.items.is_empty() && page.more(self.offset);
        self.offset += page.items.len();
        self.last.clone_from(&page.items);
        Taken {
            more: more && self.offset < MOST_ROWS,
            total: page.total,
            items: page.items,
        }
    }
}

/// What a request carries and how.
#[derive(Clone, Copy)]
enum Payload<'a> {
    Query(&'a [(&'a str, String)]),
    Signed(&'a [(&'a str, String)]),
    Form(&'a [(&'a str, String)]),
    Json(&'a Value),
}

impl fmt::Display for Expired {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("qobuz no longer accepts the sign-in")
    }
}

impl std::error::Error for Expired {}

impl fmt::Display for Missing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("qobuz has no such item")
    }
}

impl std::error::Error for Missing {}

impl fmt::Display for Unsigned {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("qobuz refused the application key")
    }
}

impl std::error::Error for Unsigned {}

impl fmt::Display for WrongPassword {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("qobuz did not accept that email and password")
    }
}

impl std::error::Error for WrongPassword {}

impl fmt::Display for Down {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("qobuz is not answering for now")
    }
}

impl std::error::Error for Down {}

/// Redeems the browser's one-time code. Only the returned session goes into the vault.
pub(crate) async fn exchange(
    http: &reqwest::Client,
    base: &str,
    app: App,
    code: &str,
    key: &str,
) -> Result<Credentials> {
    let request = http
        .get(format!("{base}oauth/callback"))
        .timeout(TIMEOUT)
        .header("X-App-Id", &app.id)
        .query(&[("code", code), ("private_key", key)]);
    let value = answer(request.send().await).await?;
    let token = value["token"]
        .as_str()
        .filter(|token| !token.is_empty())
        .context("qobuz returned no browser session")?
        .to_owned();
    let user_id = crate::wire::id(&value["user_id"]).context("qobuz returned no account id")?;
    Ok(Credentials {
        app,
        token,
        user_id,
    })
}

/// Logs in with an email or username and a password, which goes out hashed the way Qobuz's own
/// players send it, in the body rather than the url. Answers the token and the user record.
pub(crate) async fn login(
    http: &reqwest::Client,
    base: &str,
    app: &App,
    username: &str,
    password: &str,
) -> Result<(String, Value)> {
    let hashed = hex(&Md5::digest(password.as_bytes()));
    let request = http
        .post(format!("{base}user/login"))
        .timeout(TIMEOUT)
        .header("X-App-Id", &app.id)
        .form(&[
            ("username", username),
            ("password", hashed.as_str()),
            ("app_id", app.id.as_str()),
            ("device_manufacturer_id", "sonora"),
        ]);
    let answer = match answer(request.send().await).await {
        Err(error) if error.is::<Expired>() => {
            return Err(anyhow!(
                "qobuz refused direct login without confirming a password error"
            ));
        }
        answered => answered?,
    };
    let token = answer["user_auth_token"]
        .as_str()
        .filter(|token| !token.is_empty())
        .context("qobuz signed in without a token")?
        .to_owned();
    Ok((token, answer["user"].clone()))
}

/// The http client every api request goes through. It follows no redirect, since the token
/// rides in a header a redirect to another host would hand over.
pub(crate) fn http() -> Result<reqwest::Client> {
    music::tls::preconfigure(reqwest::Client::builder())
        .user_agent(concat!(
            "Sonora/",
            env!("CARGO_PKG_VERSION"),
            " (Qobuz client)"
        ))
        .connect_timeout(CONNECT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("cannot build the qobuz http client")
}

/// Reads an answer, turning Qobuz's refusals into errors a caller can tell apart. Qobuz's own
/// message goes neither into the error nor into the log, since it can echo the request.
async fn answer(sent: reqwest::Result<reqwest::Response>) -> Result<Value> {
    let response = sent
        .map_err(reqwest::Error::without_url)
        .context("cannot reach qobuz")?;
    let status = response.status();
    let body = match response.bytes().await {
        Ok(body) => body,
        Err(_) if status.is_server_error() => return Err(anyhow!(Down)),
        Err(error) => return Err(error.without_url()).context("cannot read qobuz's answer"),
    };
    let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    if let Some(error) = refusal(status, &value) {
        return Err(error);
    }
    if value.is_null() {
        return Err(anyhow!("qobuz answered {status} with no json"));
    }
    Ok(value)
}

/// The error an answer stands for, or `None` when it is a good one.
fn refusal(status: StatusCode, body: &Value) -> Option<anyhow::Error> {
    let failed = !status.is_success() || body["status"].as_str() == Some("error");
    if !failed {
        return None;
    }
    let code = body["code"]
        .as_u64()
        .or_else(|| body["code"].as_str()?.parse().ok())
        .unwrap_or_else(|| u64::from(status.as_u16()));
    let message = body["message"]
        .as_str()
        .unwrap_or_default()
        .to_ascii_lowercase();
    log::debug!("qobuz: refused with {status}, code {code}");
    let says = |words: &[&str]| words.iter().any(|word| message.contains(word));
    let signature = says(&["request_sig", "signature", "app_id", "app secret"]);
    let unstreamable = says(&[
        "not streamable",
        "not available",
        "streaming rights",
        "format",
    ]);
    let unplanned = body["restrictions"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|restriction| restriction["code"].as_str() == Some(NO_PLAN));
    Some(match (status.as_u16(), code) {
        // a server error is Qobuz down, whatever its body goes on to say
        (500..=599, _) | (_, 500..=599) => anyhow!(Down),
        (429, _) | (_, 429) => anyhow!(music::Throttled),
        _ if unplanned => anyhow!(music::Unsubscribed { upgrade: UPGRADE }),
        _ if says(&["invalid app_id", "invalid app id", "invalid application id"]) => {
            anyhow!(Unsigned)
        }
        _ if says(&[
            "invalid username/email and password",
            "invalid username or password",
        ]) =>
        {
            anyhow!(WrongPassword)
        }
        (401, _) | (_, 401) => anyhow!(Expired),
        _ if signature => anyhow!(Unsigned),
        _ if says(&["auth token", "authentication"]) => anyhow!(Expired),
        (404, _) | (_, 404) => anyhow!(Missing),
        (403, _) | (_, 403) if unstreamable => anyhow!(Missing),
        _ => anyhow!("qobuz refused the request with {status}, code {code}"),
    })
}

/// The signature of a request: the md5 of the endpoint without its slash, every field name
/// and value in name order, the time and the application's key.
fn signature(endpoint: &str, fields: &[(&str, String)], stamp: &str, secret: &str) -> String {
    let sorted: BTreeMap<&str, &str> = fields
        .iter()
        .map(|(name, value)| (*name, value.as_str()))
        .collect();
    let mut text = endpoint.replace('/', "");
    for (name, value) in sorted {
        text.push_str(name);
        text.push_str(value);
    }
    text.push_str(stamp);
    text.push_str(secret);
    hex(&Md5::digest(text.as_bytes()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The time in whole seconds since the epoch, as Qobuz dates its requests and reports.
pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::Arc;

    use serde_json::json;

    use super::*;

    /// reqwest wants a rustls provider chosen before it builds a client.
    pub(crate) fn crypto() {
        rustls::crypto::ring::default_provider()
            .install_default()
            .ok();
    }

    /// A stand-in Qobuz that answers each request in turn with the next canned answer and keeps
    /// every request it was sent, head and body, for a test to look at.
    pub(crate) struct Server {
        pub base: String,
        pub requests: Arc<Mutex<Vec<String>>>,
    }

    impl Server {
        pub(crate) fn start(answers: Vec<(u16, Value)>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
            let base = format!("http://{}/", listener.local_addr().expect("an address"));
            let requests = Arc::new(Mutex::new(Vec::new()));
            let kept = requests.clone();
            std::thread::spawn(move || {
                for (status, body) in answers {
                    let Ok((mut socket, _)) = listener.accept() else {
                        return;
                    };
                    let request = read_request(&mut socket);
                    lock(&kept).push(request);
                    // a string answers as it is, for a page or a script rather than json
                    let body = match body {
                        Value::String(text) => text,
                        body => body.to_string(),
                    };
                    let reply = format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    socket.write_all(reply.as_bytes()).ok();
                }
            });
            Self { base, requests }
        }

        pub(crate) fn sent(&self) -> Vec<String> {
            lock(&self.requests).clone()
        }
    }

    fn read_request(socket: &mut std::net::TcpStream) -> String {
        socket.set_read_timeout(Some(Duration::from_secs(5))).ok();
        let mut request = Vec::new();
        let mut chunk = [0; 4096];
        while let Ok(read) = socket.read(&mut chunk) {
            if read == 0 {
                break;
            }
            request.extend_from_slice(&chunk[..read]);
            let text = String::from_utf8_lossy(&request);
            let Some(end) = text.find("\r\n\r\n") else {
                continue;
            };
            let length = text[..end]
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())?
                })
                .unwrap_or(0);
            if request.len() >= end + 4 + length {
                break;
            }
        }
        String::from_utf8_lossy(&request).into_owned()
    }

    pub(crate) fn credentials() -> Credentials {
        Credentials {
            app: App {
                id: "123456".into(),
                secret: "fixture-key".into(),
            },
            token: "fixture-token".into(),
            user_id: "42".into(),
        }
    }

    pub(crate) fn api(server: &Server) -> Api {
        crypto();
        Api::at(&server.base, reqwest::Client::new(), credentials(), false)
    }

    /// The query of a request line, decoded into names and values.
    pub(crate) fn query(request: &str) -> BTreeMap<String, String> {
        let target = request
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or_default();
        reqwest::Url::parse(&format!("http://fixture{target}"))
            .map(|url| {
                url.query_pairs()
                    .map(|(a, b)| (a.into_owned(), b.into_owned()))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn signs_fields_in_name_order() {
        let fields = [
            ("track_id", "99".to_owned()),
            ("intent", "stream".to_owned()),
            ("format_id", "27".to_owned()),
        ];
        assert_eq!(
            signature("track/getFileUrl", &fields, "1234", "key"),
            hex(&Md5::digest(
                b"trackgetFileUrlformat_id27intentstreamtrack_id991234key"
            ))
        );
    }

    #[test]
    fn tells_refusals_apart() {
        let refused = |status: u16, body: Value| {
            refusal(StatusCode::from_u16(status).unwrap(), &body).unwrap()
        };
        assert!(
            refused(401, json!({"message": "User authentication is required."})).is::<Expired>()
        );
        assert!(
            refused(
                400,
                json!({"status": "error", "code": 401, "message": "Invalid user auth token"})
            )
            .is::<Expired>()
        );
        assert!(
            refused(
                400,
                json!({"message": "Invalid Request Signature parameter (request_sig)"})
            )
            .is::<Unsigned>()
        );
        assert!(
            refused(
                400,
                json!({"message": "Invalid or missing app_id parameter"})
            )
            .is::<Unsigned>()
        );
        assert!(
            refused(404, json!({"message": "No result matching given argument"})).is::<Missing>()
        );
        assert!(refused(429, Value::Null).is::<music::Throttled>());
        assert!(refusal(StatusCode::OK, &json!({"status": "success"})).is_none());
    }

    #[test]
    fn an_error_never_carries_what_qobuz_echoed() {
        let error = refusal(
            StatusCode::BAD_REQUEST,
            &json!({"status": "error", "code": 400, "message": "bad value fixture-token"}),
        )
        .unwrap();
        assert!(!format!("{error:#}").contains("fixture-token"));
    }

    #[tokio::test]
    async fn browser_callback_uses_the_code_and_returns_the_account() {
        crypto();
        let server = Server::start(vec![(200, json!({"user_id": 57, "token": "session"}))]);
        let grant = exchange(
            &http().unwrap(),
            &server.base,
            credentials().app,
            "one+use",
            "fixture",
        )
        .await
        .unwrap();
        assert_eq!(grant.user_id, "57");
        assert_eq!(grant.token, "session");
        let sent = server.sent();
        assert!(sent[0].starts_with("GET /oauth/callback?"));
        assert_eq!(query(&sent[0])["code"], "one+use");
        assert_eq!(query(&sent[0])["private_key"], "fixture");
    }

    #[tokio::test]
    async fn the_password_goes_out_hashed_in_the_body() {
        crypto();
        let server = Server::start(vec![(
            200,
            json!({"user_auth_token": "new-token", "user": {"id": 57, "display_name": "Me"}}),
        )]);
        let app = credentials().app;
        let (token, user) = login(
            &http().unwrap(),
            &server.base,
            &app,
            "me+test@example.test",
            "private-password",
        )
        .await
        .unwrap();
        assert_eq!(token, "new-token");
        assert_eq!(user["id"], 57);
        let sent = server.sent();
        assert!(sent[0].starts_with("POST /user/login "));
        let headers = sent[0]
            .split_once("\r\n\r\n")
            .unwrap()
            .0
            .to_ascii_lowercase();
        assert!(headers.contains("user-agent: sonora/"));
        assert!(headers.contains(&format!("x-app-id: {}", app.id)));
        assert!(headers.contains("content-type: application/x-www-form-urlencoded"));
        let hashed = hex(&Md5::digest(b"private-password"));
        let body = sent[0].split_once("\r\n\r\n").unwrap().1;
        assert_eq!(
            body,
            format!(
                "username=me%2Btest%40example.test&password={hashed}&app_id={}&device_manufacturer_id=sonora",
                app.id
            )
        );
        assert!(!sent[0].contains("private-password"));
        assert!(!sent[0].lines().next().unwrap().contains(&hashed));
    }

    #[tokio::test]
    async fn an_invalid_app_id_is_not_a_password_failure() {
        crypto();
        let server = Server::start(vec![(401, json!({"message": "Invalid app_id"}))]);
        let error = login(
            &reqwest::Client::new(),
            &server.base,
            &credentials().app,
            "me",
            "test",
        )
        .await
        .unwrap_err();
        assert!(error.is::<Unsigned>());
        assert!(!error.is::<WrongPassword>());
    }

    #[tokio::test]
    async fn a_generic_login_refusal_does_not_blame_the_password() {
        crypto();
        let server = Server::start(vec![(
            401,
            json!({"message":"User authentication is required."}),
        )]);
        let error = login(
            &http().unwrap(),
            &server.base,
            &credentials().app,
            "me",
            "test",
        )
        .await
        .unwrap_err();
        assert!(!error.is::<WrongPassword>());
        assert!(!error.is::<Expired>());
    }

    #[tokio::test]
    async fn a_refused_login_is_a_wrong_password() {
        crypto();
        let server = Server::start(vec![(
            401,
            json!({"status": "error", "code": 401, "message": "Invalid username/email and password combination."}),
        )]);
        let app = credentials().app;
        let error = login(&reqwest::Client::new(), &server.base, &app, "me", "nope")
            .await
            .unwrap_err();
        assert!(error.is::<WrongPassword>());
    }

    #[tokio::test]
    async fn requests_carry_the_token_and_a_signature_when_signed() {
        let server = Server::start(vec![(200, json!({"ok": true})), (200, json!({"ok": true}))]);
        let api = api(&server);
        api.get("track/get", &[("track_id", "1".into())])
            .await
            .unwrap();
        let fields = [
            ("track_id", "9".to_owned()),
            ("format_id", "6".to_owned()),
            ("intent", "stream".to_owned()),
        ];
        api.signed("track/getFileUrl", &fields).await.unwrap();
        let sent = server.sent();
        assert!(
            sent[0]
                .to_ascii_lowercase()
                .contains("x-user-auth-token: fixture-token")
        );
        assert!(sent[0].to_ascii_lowercase().contains("x-app-id: 123456"));
        assert!(!query(&sent[0]).contains_key("request_sig"));
        let signed = query(&sent[1]);
        assert_eq!(
            signed["request_sig"],
            signature(
                "track/getFileUrl",
                &fields,
                &signed["request_ts"],
                "fixture-key"
            )
        );
    }

    #[tokio::test]
    async fn pages_until_the_total_is_read() {
        let server = Server::start(vec![
            (
                200,
                json!({"tracks": {"items": [{"id": 1}, {"id": 2}], "total": 3}}),
            ),
            (200, json!({"tracks": {"items": [{"id": 3}], "total": 3}})),
        ]);
        let api = api(&server);
        let rows = api
            .all("favorite/getUserFavorites", "tracks", &[])
            .await
            .unwrap();
        assert_eq!(rows.len(), 3);
        let sent = server.sent();
        assert_eq!(query(&sent[0])["offset"], "0");
        assert_eq!(query(&sent[1])["offset"], "2");
    }

    #[test]
    fn a_refused_token_wins_over_words_about_the_key() {
        let error = refusal(
            StatusCode::UNAUTHORIZED,
            &json!({"message": "Invalid user auth token for this app_id"}),
        )
        .unwrap();
        assert!(error.is::<Expired>());
    }

    #[test]
    fn a_server_error_is_qobuz_down_whatever_its_body_says() {
        let error = refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({"status": "error", "code": 401, "message": "Invalid request_sig"}),
        )
        .unwrap();
        assert!(error.is::<Down>());
        let coded = refusal(StatusCode::OK, &json!({"status": "error", "code": 503})).unwrap();
        assert!(coded.is::<Down>());
    }

    #[test]
    fn a_refusal_naming_no_plan_is_unsubscribed() {
        let error = refusal(
            StatusCode::FORBIDDEN,
            &json!({"status": "error", "restrictions": [{"code": "UserUncredentialed"}]}),
        )
        .unwrap();
        assert!(error.is::<music::Unsubscribed>());
    }

    #[tokio::test]
    async fn a_page_that_only_starts_like_the_last_one_is_kept() {
        let server = Server::start(vec![
            (
                200,
                json!({"tracks": {"items": [{"id": 1}, {"id": 2}], "total": 4}}),
            ),
            (
                200,
                json!({"tracks": {"items": [{"id": 1}, {"id": 3}], "total": 4}}),
            ),
        ]);
        let rows = api(&server)
            .all("playlist/get", "tracks", &[])
            .await
            .unwrap();
        assert_eq!(rows.len(), 4);
    }

    #[tokio::test]
    async fn a_refused_token_marks_the_session_dead() {
        let server = Server::start(vec![(401, json!({"status": "error", "code": 401}))]);
        let api = api(&server);
        assert!(api.alive());
        assert!(api.get("user/get", &[]).await.is_err());
        assert!(!api.alive());
    }

    #[test]
    fn a_format_refusal_steps_down_and_a_server_error_is_qobuz_down() {
        let format = refusal(
            StatusCode::FORBIDDEN,
            &json!({"message": "Format not available for this track"}),
        )
        .unwrap();
        assert!(format.is::<Missing>());
        let down = refusal(StatusCode::SERVICE_UNAVAILABLE, &Value::Null).unwrap();
        assert!(down.is::<Down>());
    }

    #[tokio::test]
    async fn a_repeated_page_ends_the_listing() {
        let page = json!({"tracks": {"items": [{"id": 1}, {"id": 2}], "total": 5}});
        let server = Server::start(vec![(200, page.clone()), (200, page)]);
        let rows = api(&server).all("album/get", "tracks", &[]).await.unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(server.sent().len(), 2);
    }

    #[tokio::test]
    async fn a_refused_key_is_read_again_from_the_web_player_and_retried() {
        let key = "0123456789abcdef0123456789abcdef";
        let encoded = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, key);
        let bundle = format!(
            r#"production:{{api:{{appId:"7654321"}}}};b.initialization=function(){{a.initialSeed("{}",window.utimezone.london)}};{{london:0,timezones:[{{offset:"GMT",name:"Europe/London",info:"{}",extras:"{}"}}]}}"#,
            &encoded[..4],
            &encoded[4..],
            "A".repeat(44),
        );
        let server = Server::start(vec![
            (
                400,
                json!({"status": "error", "code": 400, "message": "Invalid Request Signature parameter (request_sig)"}),
            ),
            (
                200,
                json!(r#"<script src="/resources/1.0/bundle.js"></script>"#),
            ),
            (200, Value::String(bundle)),
            (200, json!({"url": "https://cdn.test/full"})),
        ]);
        let api = api(&server).player(&server.base);
        let fields = [("track_id", "9".to_owned())];
        api.signed("track/getFileUrl", &fields).await.unwrap();
        let sent = server.sent();
        assert_eq!(sent.len(), 4);
        assert!(sent[1].starts_with("GET /login "));
        assert!(sent[3].to_ascii_lowercase().contains("x-app-id: 7654321"));
        let retried = query(&sent[3]);
        assert_eq!(
            retried["request_sig"],
            signature("track/getFileUrl", &fields, &retried["request_ts"], key)
        );
        assert_eq!(api.credentials().app.id, "7654321");
    }
}

#[cfg(test)]
mod live {
    use super::*;

    /// Check the live player's configuration parser without submitting account details.
    #[tokio::test]
    #[ignore = "contacts the live Qobuz web player"]
    async fn qobuz_discovery_probe() -> Result<()> {
        tests::crypto();
        app::discover(&http()?, app::PLAYER).await?;
        Ok(())
    }

    /// Exercise the production login request in a terminal without reading or writing the vault.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "interactive Qobuz account check, run with --ignored --nocapture"]
    async fn qobuz_login_probe() -> Result<()> {
        use std::process::{Command, Stdio};

        tests::crypto();
        let http = http()?;
        let app = app::discover(&http, app::PLAYER).await?;
        eprintln!("Qobuz app discovery succeeded. Enter your email:");
        let mut email = String::new();
        std::io::stdin().read_line(&mut email)?;
        anyhow::ensure!(!email.trim().is_empty(), "missing email");
        let prompt = Command::new("systemd-ask-password")
            .args(["--timeout=120", "Qobuz password"])
            .stdin(Stdio::inherit())
            .stderr(Stdio::inherit())
            .output()?;
        anyhow::ensure!(prompt.status.success(), "password prompt cancelled");
        let input = std::str::from_utf8(&prompt.stdout)?;
        let password = input.strip_suffix('\n').unwrap_or(input);
        anyhow::ensure!(!password.is_empty(), "missing password");
        let (token, user) = login(&http, BASE, &app, email.trim(), password).await?;
        anyhow::ensure!(crate::wire::profile(&user).is_some(), "no account returned");
        eprintln!("Qobuz accepted direct login. No session saved.");
        let request = http
            .get(format!("{BASE}catalog/search"))
            .timeout(TIMEOUT)
            .header("X-App-Id", &app.id)
            .header("X-User-Auth-Token", token)
            .query(&[("query", "Bach"), ("limit", "1")]);
        let reply = answer(request.send().await)
            .await
            .context("authenticated search failed")?;
        anyhow::ensure!(
            reply["tracks"]["items"]
                .as_array()
                .is_some_and(|tracks| !tracks.is_empty()),
            "no catalog tracks returned"
        );
        eprintln!("Authenticated catalog search succeeded.");
        Ok(())
    }
}
