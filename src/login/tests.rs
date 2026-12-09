use super::*;
use crate::providers::CapturedAccount;
use crate::providers::LoginCapture;
use crate::providers::LoginFlow;
use crate::providers::PResult;
use crate::providers::ProviderError;
use std::io::{BufRead, BufReader, Read};
use std::sync::atomic::AtomicBool;

fn spec(token_url: &'static str, style: TokenRequestStyle) -> LoginSpec {
    LoginSpec {
        authorize_url: "https://auth.example.com/oauth/authorize",
        token_url,
        client_id: "client-123",
        scopes: &["user:profile", "user:inference"],
        redirect_port: None,
        fallback_redirect_port: None,
        redirect_host: "localhost",
        redirect_path: "/callback",
        extra_authorize_params: &[("code", "true")],
        login_hint_param: Some("login_hint"),
        token_request: style,
    }
}

#[test]
fn pkce_matches_the_rfc_7636_test_vector() {
    assert_eq!(
        challenge_for("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
        "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
    );
    let p = pkce();
    assert_eq!(p.verifier.len(), 43, "32 bytes, base64url, no padding");
    assert_eq!(p.challenge, challenge_for(&p.verifier));
    assert_ne!(pkce().verifier, p.verifier);
}

#[test]
fn authorize_url_carries_every_oauth_param() {
    let s = spec("http://unused", TokenRequestStyle::Form);
    let url = authorize_url(
        &s,
        "chal",
        "st8",
        "http://localhost:5/callback",
        Some("dev@example.com"),
    )
    .unwrap();
    let u = url::Url::parse(&url).unwrap();
    let q: std::collections::HashMap<_, _> = u.query_pairs().into_owned().collect();
    assert_eq!(u.host_str(), Some("auth.example.com"));
    assert_eq!(q["code"], "true");
    assert_eq!(q["client_id"], "client-123");
    assert_eq!(q["response_type"], "code");
    assert_eq!(q["redirect_uri"], "http://localhost:5/callback");
    assert_eq!(q["scope"], "user:profile user:inference");
    assert_eq!(q["code_challenge"], "chal");
    assert_eq!(q["code_challenge_method"], "S256");
    assert_eq!(q["state"], "st8");
    assert_eq!(q["login_hint"], "dev@example.com");
}

#[test]
fn authorize_url_omits_the_hint_when_the_vendor_has_none() {
    let mut s = spec("http://unused", TokenRequestStyle::Form);
    s.login_hint_param = None;
    let url = authorize_url(
        &s,
        "c",
        "s",
        "http://localhost:5/callback",
        Some("a@example.com"),
    )
    .unwrap();
    assert!(!url.contains("example.com&") && !url.contains("login_hint"));
}

#[test]
fn parse_callback_accepts_only_our_path_and_state() {
    assert_eq!(
        parse_callback("/callback?code=abc&state=S", "/callback", "S"),
        Callback::Code("abc".into())
    );
    assert_eq!(
        parse_callback("/callback?code=abc&state=OTHER", "/callback", "S"),
        Callback::Ignore
    );
    assert_eq!(
        parse_callback("/favicon.ico", "/callback", "S"),
        Callback::Ignore
    );
    assert_eq!(
        parse_callback("/callback?state=S", "/callback", "S"),
        Callback::Ignore
    );
    assert_eq!(
        parse_callback("/callback?error=access_denied&state=S", "/callback", "S"),
        Callback::Denied("access_denied".into())
    );
    assert_eq!(
        parse_callback(
            "/callback?error=access_denied&error_description=User%20said%20no&state=S",
            "/callback",
            "S"
        ),
        Callback::Denied("User said no".into())
    );
    // An error callback must carry OUR state: a stray local page hitting the
    // loopback port with `error=` and no/other state must not abort sign-in.
    assert_eq!(
        parse_callback("/callback?error=x", "/callback", "S"),
        Callback::Ignore
    );
    assert_eq!(
        parse_callback("/callback?error=x&state=OTHER", "/callback", "S"),
        Callback::Ignore
    );
    // An empty code is never forwarded to the token exchange.
    assert_eq!(
        parse_callback("/callback?code=&state=S", "/callback", "S"),
        Callback::Ignore
    );
}

fn get(url: &str) -> String {
    let u = url::Url::parse(url).unwrap();
    let mut s = std::net::TcpStream::connect(("127.0.0.1", u.port().unwrap())).unwrap();
    let target = match u.query() {
        Some(q) => format!("{}?{q}", u.path()),
        None => u.path().to_string(),
    };
    write!(s, "GET {target} HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    out
}

#[test]
fn loopback_serves_the_redirect_and_returns_the_code() {
    let s = spec("http://unused", TokenRequestStyle::Form);
    let lb = Loopback::bind(&s).unwrap();
    assert!(lb.redirect_uri.starts_with("http://localhost:"));
    assert!(lb.redirect_uri.ends_with("/callback"));
    let base = lb.redirect_uri.clone();
    let client = std::thread::spawn(move || {
        let stray = get(&base.replace("/callback", "/favicon.ico"));
        let done = get(&format!("{base}?code=the-code&state=S1"));
        (stray, done)
    });
    let code = lb
        .wait_for_code("S1", Duration::from_secs(10), &AtomicBool::new(false))
        .unwrap();
    assert_eq!(code, "the-code");
    let (stray, done) = client.join().unwrap();
    assert!(stray.starts_with("HTTP/1.1 404"));
    assert!(done.starts_with("HTTP/1.1 200") && done.contains("Sign-in received"));
}

#[test]
fn loopback_reports_a_denied_sign_in() {
    let lb = Loopback::bind(&spec("http://unused", TokenRequestStyle::Form)).unwrap();
    let url = format!("{}?error=access_denied&state=S2", lb.redirect_uri);
    let client = std::thread::spawn(move || get(&url));
    let err = lb
        .wait_for_code("S2", Duration::from_secs(10), &AtomicBool::new(false))
        .unwrap_err();
    assert!(format!("{err}").contains("access_denied"));
    client.join().unwrap();
}

#[test]
fn loopback_stops_when_the_window_is_closed() {
    let lb = Loopback::bind(&spec("http://unused", TokenRequestStyle::Form)).unwrap();
    let start = Instant::now();
    let err = lb
        .wait_for_code("S", Duration::from_secs(30), &AtomicBool::new(true))
        .unwrap_err();
    assert!(format!("{err}").contains("closed"));
    assert!(start.elapsed() < Duration::from_secs(2));
}

/// One-shot token endpoint: returns `body` and hands back the raw request.
fn token_server(
    status: u16,
    body: &'static str,
) -> (&'static str, std::thread::JoinHandle<String>) {
    let (url, h) = token_server_seq(vec![(status, body)]);
    (url, std::thread::spawn(move || h.join().unwrap().remove(0)))
}

/// A token endpoint answering each request with the next (status, body).
fn token_server_seq(
    replies: Vec<(u16, &'static str)>,
) -> (&'static str, std::thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url: &'static str = Box::leak(
        format!("http://{}/v1/oauth/token", listener.local_addr().unwrap()).into_boxed_str(),
    );
    let handle = std::thread::spawn(move || {
        let mut seen = Vec::new();
        for (status, body) in replies {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&stream);
            let mut head = String::new();
            let mut len = 0usize;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
                head.push_str(&line);
                if line == "\r\n" {
                    break;
                }
            }
            let mut req_body = vec![0u8; len];
            reader.read_exact(&mut req_body).unwrap();
            let mut s = &stream;
            write!(
            s,
            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
            seen.push(head + &String::from_utf8(req_body).unwrap());
        }
        seen
    });
    (url, handle)
}

#[test]
fn exchange_posts_json_with_verifier_and_state() {
    let (url, req) = token_server(
        200,
        r#"{"access_token":"at","refresh_token":"rt","expires_in":60}"#,
    );
    let s = spec(
        url,
        TokenRequestStyle::Json {
            include_state: true,
        },
    );
    let tok = exchange(
        &s,
        "the-code",
        "the-verifier",
        "S9",
        "http://localhost:7/callback",
        &[],
    )
    .unwrap();
    assert_eq!(tok["access_token"], "at");
    let req = req.join().unwrap();
    assert!(req
        .to_ascii_lowercase()
        .contains("content-type: application/json"));
    let body: serde_json::Value =
        serde_json::from_str(req.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(body["grant_type"], "authorization_code");
    assert_eq!(body["code"], "the-code");
    assert_eq!(body["code_verifier"], "the-verifier");
    assert_eq!(body["redirect_uri"], "http://localhost:7/callback", &[]);
    assert_eq!(body["client_id"], "client-123");
    assert_eq!(body["state"], "S9");
}

#[test]
fn exchange_can_post_a_form() {
    let (url, req) = token_server(200, r#"{"access_token":"at"}"#);
    let s = spec(url, TokenRequestStyle::Form);
    exchange(&s, "c0de", "v", "S", "http://localhost:7/callback", &[]).unwrap();
    let req = req.join().unwrap();
    assert!(req
        .to_ascii_lowercase()
        .contains("application/x-www-form-urlencoded"));
    let body = req.split("\r\n\r\n").nth(1).unwrap();
    assert!(body.contains("grant_type=authorization_code") && body.contains("code_verifier=v"));
    assert!(!body.contains("state="), "form style doesn't echo state");
}

#[test]
fn exchange_reports_a_rejected_code_without_its_body() {
    let (url, req) = token_server(400, r#"{"error":"invalid_grant","secret":"leak"}"#);
    let s = spec(
        url,
        TokenRequestStyle::Json {
            include_state: true,
        },
    );
    let err = format!(
        "{:#}",
        exchange(&s, "c", "v", "S", "http://localhost:7/callback", &[]).unwrap_err()
    );
    assert!(err.contains("400") && !err.contains("leak"), "{err}");
    req.join().unwrap();
}

#[test]
fn exchange_tries_each_client_secret_until_one_is_not_invalid_client() {
    // Google's installed-app clients need a client_secret; usagio reads
    // candidates from the vendor binary and the wrong ones get invalid_client.
    let (url, reqs) = token_server_seq(vec![
        (401, r#"{"error":"invalid_client"}"#),
        (200, r#"{"access_token":"at"}"#),
    ]);
    let s = spec(url, TokenRequestStyle::Form);
    let secrets = ["GOCSPX-wrong".to_string(), "GOCSPX-right".to_string()];
    let tok = exchange(&s, "c0de", "v", "S", "http://localhost:7/cb", &secrets).unwrap();
    assert_eq!(tok["access_token"], "at");
    let reqs = reqs.join().unwrap();
    assert!(
        reqs[0].contains("client_secret=GOCSPX-wrong"),
        "{}",
        reqs[0]
    );
    assert!(
        reqs[1].contains("client_secret=GOCSPX-right"),
        "{}",
        reqs[1]
    );
    assert!(reqs[1].contains("code=c0de"), "the same code is reused");
}

#[test]
fn exchange_stops_at_a_rejection_that_is_not_the_client() {
    let (url, reqs) = token_server_seq(vec![(400, r#"{"error":"invalid_grant"}"#)]);
    let s = spec(url, TokenRequestStyle::Form);
    let secrets = ["a".to_string(), "b".to_string()];
    let err = format!(
        "{:#}",
        exchange(&s, "c", "v", "S", "http://localhost:7/cb", &secrets).unwrap_err()
    );
    assert!(err.contains("400"), "{err}");
    assert_eq!(
        reqs.join().unwrap().len(),
        1,
        "no second secret after invalid_grant"
    );
}

#[test]
fn exchange_without_secrets_sends_none() {
    let (url, req) = token_server(200, r#"{"access_token":"at"}"#);
    let s = spec(url, TokenRequestStyle::Form);
    exchange(&s, "c", "v", "S", "http://localhost:7/cb", &[]).unwrap();
    assert!(!req.join().unwrap().contains("client_secret"));
}

#[test]
fn a_sign_in_as_someone_else_is_refused() {
    assert!(check_signed_in_as("dev@example.com", Some("DEV@example.com")).is_ok());
    assert!(check_signed_in_as("new@example.com", None).is_ok());
    let err = check_signed_in_as("other@example.com", Some("dev@example.com")).unwrap_err();
    assert!(format!("{err}").contains("nothing was changed"));
}

#[test]
fn each_account_gets_its_own_cookie_store() {
    assert_eq!(
        store_id("claude", "Dev@Example.com"),
        store_id("claude", "dev@example.com")
    );
    assert_ne!(
        store_id("claude", "dev@example.com"),
        store_id("claude", "dev2@example.com")
    );
    assert_ne!(
        store_id("claude", "dev@example.com"),
        store_id("codex", "dev@example.com")
    );
}

#[test]
fn expiry_warning_fires_once_per_expiry_inside_the_window() {
    let day = 86_400_000;
    let now = 100 * day;
    assert!(!should_warn_expiry(None, now, None));
    assert!(
        !should_warn_expiry(Some(now + 4 * day), now, None),
        "outside the window"
    );
    assert!(should_warn_expiry(Some(now + 2 * day), now, None));
    assert!(
        !should_warn_expiry(Some(now + 2 * day), now, Some(now + 2 * day)),
        "already warned"
    );
    assert!(
        should_warn_expiry(Some(now + 2 * day), now, Some(now - 30 * day)),
        "a newer expiry"
    );
    assert!(
        !should_warn_expiry(Some(now - 1), now, None),
        "already dead"
    );
}

#[test]
fn an_add_never_reuses_an_existing_store_or_expects_an_account() {
    let a = new_store_key();
    assert!(a.starts_with("new:"));
    assert_ne!(a, new_store_key());
    assert_ne!(
        store_id("claude", &a),
        store_id("claude", "dev@example.com")
    );
    let add = Target::Add { store: a.clone() };
    assert_eq!(add.expected(), None);
    assert_eq!(add.new_store(), Some(a.as_str()));
    let renew = Target::Renew("dev@example.com".into());
    assert_eq!(renew.expected(), Some("dev@example.com"));
    assert_eq!(renew.new_store(), None);
}

#[test]
fn transient_accept_errors_are_retried_not_fatal() {
    use std::io::ErrorKind::*;
    for k in [WouldBlock, Interrupted, ConnectionAborted, ConnectionReset] {
        assert!(is_transient_accept_error(k), "{k:?} must be retried");
    }
    for k in [PermissionDenied, AddrInUse, InvalidInput] {
        assert!(!is_transient_accept_error(k), "{k:?} must stay fatal");
    }
}

#[test]
fn a_cancelled_flow_frees_its_port_before_it_returns() {
    let lb = Loopback::bind(&spec("http://unused", TokenRequestStyle::Form)).unwrap();
    let port = lb.port();
    let cancel = AtomicBool::new(true);
    let r = wait_and_release(lb, "st", Duration::from_secs(5), &cancel);
    assert!(r.is_err());
    TcpListener::bind(("127.0.0.1", port)).expect("port must be bindable right after cancel");
}

#[test]
fn supersede_cancels_and_marks_the_flow() {
    let p = Progress::default();
    assert!(!p.is_superseded());
    p.supersede();
    assert!(p.is_cancelled() && p.is_superseded());
    let q = Progress::default();
    q.cancel();
    assert!(!q.is_superseded(), "a closed window is not a supersede");
}

#[test]
fn an_idle_connection_does_not_delay_cancel() {
    // A browser preconnect that never sends a request must not hold the
    // listener (and its fixed port) past a supersede/cancel.
    let lb = Loopback::bind(&spec("http://unused", TokenRequestStyle::Form)).unwrap();
    let port = lb.port();
    let idle = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    let cancel = std::sync::Arc::new(AtomicBool::new(false));
    let c = std::sync::Arc::clone(&cancel);
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(400));
        c.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    let start = Instant::now();
    let err = lb
        .wait_for_code("S", Duration::from_secs(30), &cancel)
        .unwrap_err();
    let took = start.elapsed();
    canceller.join().unwrap();
    drop(idle);
    assert!(format!("{err}").contains("closed"), "{err}");
    assert!(took < Duration::from_millis(1500), "cancel took {took:?}");
}

/// Run `wait_for_code` on a worker with no client ever connecting; the result
/// arrives on the channel, or the receive times out if accept() blocks.
fn wait_in_background(
    timeout: Duration,
    cancel: Arc<AtomicBool>,
) -> std::sync::mpsc::Receiver<Result<String>> {
    let lb = Loopback::bind(&spec("http://unused", TokenRequestStyle::Form)).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(lb.wait_for_code("S", timeout, &cancel));
    });
    rx
}

#[test]
fn closing_the_window_while_waiting_in_accept_ends_the_wait() {
    let cancel = Arc::new(AtomicBool::new(false));
    let rx = wait_in_background(Duration::from_secs(30), Arc::clone(&cancel));
    std::thread::sleep(Duration::from_millis(200));
    cancel.store(true, Ordering::SeqCst);
    let r = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("wait_for_code never re-checked cancel: accept() blocked");
    assert!(format!("{}", r.unwrap_err()).contains("closed"));
}

#[test]
fn a_sign_in_nobody_completes_times_out() {
    let rx = wait_in_background(Duration::from_millis(300), Arc::new(AtomicBool::new(false)));
    let r = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("wait_for_code never re-checked its deadline: accept() blocked");
    assert!(format!("{}", r.unwrap_err()).contains("timed out"));
}

/// A provider with a loopback login and nothing else, to drive [`start`].
struct LoginOnly;

impl Provider for LoginOnly {
    fn provider_id(&self) -> &'static str {
        "t-login-only"
    }
    fn display_name(&self) -> &'static str {
        "LoginOnly"
    }
    fn capabilities(&self) -> crate::providers::trait_def::Capabilities {
        use crate::providers::trait_def::{Capabilities, CaptureMode, SecretBackend};
        Capabilities {
            supports_usage: false,
            supports_switching: false,
            supports_launch: false,
            supports_remove: false,
            supports_email_capture: false,
            secret_backend: SecretBackend::File,
            capture_mode: CaptureMode::CredsOnDisk,
        }
    }

    fn login_capture(&self) -> Option<&dyn LoginCapture> {
        Some(self)
    }

    fn login_flow(&self) -> Option<&dyn LoginFlow> {
        Some(self)
    }
}

impl LoginCapture for LoginOnly {
    fn capture_current_login(
        &self,
    ) -> crate::providers::trait_def::PResult<Option<crate::providers::trait_def::CapturedAccount>>
    {
        Ok(None)
    }
}

impl LoginFlow for LoginOnly {
    fn login_spec(&self) -> LoginSpec {
        spec("http://unused", TokenRequestStyle::Form)
    }

    fn complete_login(&self, token_response: &serde_json::Value) -> PResult<CapturedAccount> {
        let _ = token_response;
        Err(ProviderError::Unsupported)
    }
}

static LOGIN_ONLY: LoginOnly = LoginOnly;

#[test]
fn start_releases_the_redirect_port_before_on_done_runs() {
    use std::sync::atomic::AtomicU16;
    let _home = crate::store::ScopedConfigDir::new();
    let port = Arc::new(AtomicU16::new(0));
    let seen = Arc::clone(&port);
    let (tx, rx) = std::sync::mpsc::channel();
    let started = start(
        &LOGIN_ONLY,
        Target::Renew("dev@example.com".into()),
        move |result: Result<Renewed>| {
            // A successor started from here binds the same port: it must be
            // free already, not only once the worker thread exits.
            let port = seen.load(Ordering::SeqCst);
            let free = TcpListener::bind(("127.0.0.1", port)).is_ok();
            let _ = tx.send((result.is_err(), free));
        },
    )
    .unwrap();
    let url = url::Url::parse(&started.url).unwrap();
    let redirect = url
        .query_pairs()
        .find(|(k, _)| k == "redirect_uri")
        .map(|(_, v)| url::Url::parse(&v).unwrap())
        .unwrap();
    port.store(redirect.port().unwrap(), Ordering::SeqCst);
    started.progress.cancel();
    let (failed, free) = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("on_done never ran: the worker could not finish");
    assert!(failed, "a cancelled flow reports an error");
    assert!(free, "the redirect port was still bound when on_done ran");
    assert!(started.progress.is_finished());
}

#[test]
fn a_localhost_redirect_owns_both_loopback_addresses() {
    // "localhost" may resolve to ::1: nobody else may hold [::1]:port.
    let lb = Loopback::bind(&spec("http://unused", TokenRequestStyle::Form)).unwrap();
    let port = lb.port();
    assert!(TcpListener::bind(("127.0.0.1", port)).is_err());
    if lb.listeners.len() == 2 {
        assert!(
            TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, port)).is_err(),
            "[::1]:{port} left free for another process to squat"
        );
    } else {
        assert!(
            TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, 0)).is_err(),
            "IPv6 loopback exists but was not bound"
        );
    }
}

#[test]
fn a_squatted_ipv6_port_is_never_used() {
    // Hold [::1]:P first; a fixed-port login on P must refuse, not listen on
    // IPv4 alone while the squatter receives the redirect.
    let Ok(squat) = TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, 0)) else {
        return; // no IPv6 loopback on this machine: nothing to squat
    };
    let port = squat.local_addr().unwrap().port();
    let mut s = spec("http://unused", TokenRequestStyle::Form);
    s.redirect_port = Some(port);
    let Err(e) = Loopback::bind(&s) else {
        panic!("bound beside a squatter on [::1]:{port}");
    };
    assert!(format!("{e:#}").contains("[::1]"), "{e:#}");
    // An ephemeral-port login just picks another port.
    let lb = Loopback::bind(&spec("http://unused", TokenRequestStyle::Form)).unwrap();
    assert_ne!(lb.port(), port);
}

#[test]
fn a_squatted_ipv6_preferred_port_falls_back_to_the_registered_one() {
    // [::1] is taken on the preferred fixed port (IPv4 is free): the login
    // must move to the registered fallback port, not fail and not listen on
    // the preferred port beside the squatter.
    let _cfg = crate::store::ScopedConfigDir::new();
    let Ok(squat) = TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, 0)) else {
        return; // no IPv6 loopback on this machine: nothing to squat
    };
    let preferred = squat.local_addr().unwrap().port();
    let fallback = loop {
        let (a, b) = two_free_ports();
        let candidate = if a == preferred { b } else { a };
        if candidate != preferred {
            break candidate;
        }
    };
    let mut s = spec("http://unused", TokenRequestStyle::Form);
    s.redirect_port = Some(preferred);
    s.fallback_redirect_port = Some(fallback);
    let lb = Loopback::bind(&s).unwrap();
    assert_eq!(lb.port(), fallback);
    assert_eq!(
        lb.redirect_uri,
        format!("http://localhost:{fallback}/callback"),
        "the redirect_uri must name the port actually bound"
    );
    assert!(
        lb.listeners
            .iter()
            .all(|l| l.local_addr().unwrap().port() == fallback),
        "nothing may listen on the squatted preferred port"
    );
    // The preferred port's IPv4 side was released again.
    assert!(TcpListener::bind(("127.0.0.1", preferred)).is_ok());
}

#[test]
fn a_literal_ipv4_redirect_binds_only_ipv4() {
    let mut s = spec("http://unused", TokenRequestStyle::Form);
    s.redirect_host = "127.0.0.1";
    let lb = Loopback::bind(&s).unwrap();
    assert_eq!(lb.listeners.len(), 1);
}

#[test]
fn the_redirect_is_served_on_ipv6_loopback_too() {
    let lb = Loopback::bind(&spec("http://unused", TokenRequestStyle::Form)).unwrap();
    if lb.listeners.len() < 2 {
        return; // no IPv6 loopback here
    }
    let port = lb.port();
    let client = std::thread::spawn(move || {
        let mut s = std::net::TcpStream::connect((std::net::Ipv6Addr::LOCALHOST, port)).unwrap();
        s.write_all(b"GET /callback?code=c6&state=S HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        out
    });
    let code = lb
        .wait_for_code("S", Duration::from_secs(5), &AtomicBool::new(false))
        .unwrap();
    assert_eq!(code, "c6");
    assert!(client.join().unwrap().starts_with("HTTP/1.1 200"));
}

/// Two loopback ports that were free a moment ago.
fn two_free_ports() -> (u16, u16) {
    let a = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let b = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    (
        a.local_addr().unwrap().port(),
        b.local_addr().unwrap().port(),
    )
}

#[test]
fn a_busy_redirect_port_falls_back_to_the_registered_one() {
    let _cfg = crate::store::ScopedConfigDir::new();
    let (preferred, fallback) = two_free_ports();
    let _held = std::net::TcpListener::bind(("127.0.0.1", preferred)).unwrap();
    let mut s = spec("http://127.0.0.1:1/token", TokenRequestStyle::Form);
    s.redirect_port = Some(preferred);
    s.fallback_redirect_port = Some(fallback);
    s.redirect_host = "127.0.0.1";
    s.redirect_path = "/auth/callback";
    let loopback = Loopback::bind(&s).unwrap();
    assert_eq!(
        loopback.redirect_uri,
        format!("http://127.0.0.1:{fallback}/auth/callback"),
        "the redirect_uri must name the port actually bound"
    );
    // Both busy: an error, not some other port.
    let _held_fallback = loopback;
    let err =
        bind_redirect_listener(preferred, Some(fallback), 2, Duration::from_millis(1)).unwrap_err();
    assert!(err.to_string().contains("in use"), "{err}");
    // Preferred free: it wins.
    drop(_held);
    let l = bind_redirect_listener(preferred, Some(fallback), 2, Duration::from_millis(1)).unwrap();
    assert_eq!(l.local_addr().unwrap().port(), preferred);
}

#[cfg(feature = "codex")]
#[test]
fn codex_registers_1457_as_its_fallback_redirect_port() {
    let spec = crate::providers::codex::new()
        .login_flow()
        .unwrap()
        .login_spec();
    assert_eq!(spec.redirect_port, Some(1455));
    assert_eq!(spec.fallback_redirect_port, Some(1457));
}
