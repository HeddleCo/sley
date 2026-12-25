//! What the built-in client carries along when a server redirects it.
//!
//! Every login here is made up, and every server is a local one.

use super::*;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Headers that must not reach another server. The last one stands for
/// `http.extraHeader`, whose name says nothing about the token inside it.
const PRIVATE: [(&str, &str); 4] = [
    ("Authorization", "Basic bWFkZTp1cA=="),
    ("Cookie", "session=made-up-cookie"),
    ("Proxy-Authorization", "Basic bWFkZTpwcm94eQ=="),
    ("X-Company-Gate", "made-up-token"),
];

/// Headers that may.
const HARMLESS: [(&str, &str); 2] = [("Git-Protocol", "version=2"), ("Range", "bytes=0-0")];

fn all_headers() -> Vec<(&'static str, &'static str)> {
    PRIVATE.into_iter().chain(HARMLESS).collect()
}

trait Stream: Read + Write {}
impl<T: Read + Write> Stream for T {}

type Tls = Option<Arc<rustls::ServerConfig>>;

/// A server that keeps every request it gets and answers by path.
struct Server {
    port: u16,
    requests: Arc<Mutex<Vec<String>>>,
    listener: Option<TcpListener>,
}

impl Server {
    /// Bound but not answering yet, so that two servers can name each other.
    fn bind() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        Self {
            port: listener.local_addr().expect("test server address").port(),
            requests: Arc::default(),
            listener: Some(listener),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    fn start(&mut self, tls: Tls, answer: impl Fn(&str) -> String + Send + 'static) {
        let listener = self.listener.take().expect("server starts once");
        let requests = Arc::clone(&self.requests);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                let mut stream: Box<dyn Stream> = match &tls {
                    None => Box::new(stream),
                    Some(config) => {
                        let connection = rustls::ServerConnection::new(Arc::clone(config))
                            .expect("TLS connection");
                        Box::new(rustls::StreamOwned::new(connection, stream))
                    }
                };
                let Some(request) = read_request(stream.as_mut()) else {
                    continue;
                };
                let path = request.split(' ').nth(1).unwrap_or_default().to_string();
                requests.lock().expect("request list").push(request);
                let _ = stream.write_all(answer(&path).as_bytes());
                let _ = stream.flush();
            }
        });
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().expect("request list").clone()
    }
}

/// The whole request, with its body, in lower case.
fn read_request(stream: &mut dyn Stream) -> Option<String> {
    let mut bytes = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            return None;
        }
        bytes.extend_from_slice(&chunk[..read]);
        let text = String::from_utf8_lossy(&bytes).to_ascii_lowercase();
        let Some((head, body)) = text.split_once("\r\n\r\n") else {
            continue;
        };
        let length = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "))
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(0);
        let complete = if head.contains("transfer-encoding: chunked") {
            body.ends_with("0\r\n\r\n")
        } else {
            body.len() >= length
        };
        if complete {
            return Some(text);
        }
    }
}

fn reply(status: u16, extra: &str) -> String {
    format!("HTTP/1.1 {status} Test\r\n{extra}Content-Length: 0\r\nConnection: close\r\n\r\n")
}

fn redirect(status: u16, location: &str) -> String {
    reply(status, &format!("Location: {location}\r\n"))
}

fn error_text(result: Result<HttpResponse>) -> String {
    result.err().expect("request must fail").to_string()
}

fn assert_only_harmless(request: &str) {
    for (name, value) in PRIVATE {
        assert!(
            !request.contains(&name.to_ascii_lowercase()),
            "{name} went to another server:\n{request}"
        );
        assert!(!request.contains(&value.to_ascii_lowercase()));
    }
    for (name, value) in HARMLESS {
        assert!(
            request.contains(&format!("{}: {value}", name.to_ascii_lowercase())),
            "{name} is missing:\n{request}"
        );
    }
}

fn assert_everything(request: &str) {
    for (name, value) in all_headers() {
        let line = format!("{name}: {value}").to_ascii_lowercase();
        assert!(request.contains(&line), "{name} is missing:\n{request}");
    }
}

#[test]
fn another_port_gets_only_harmless_headers() {
    let (mut first, mut second) = (Server::bind(), Server::bind());
    let target = second.url("/end");
    first.start(None, move |_| redirect(302, &target));
    second.start(None, |_| reply(200, ""));

    let response = UreqHttpClient::new().get(&first.url("/start"), &all_headers());

    assert_eq!(response.expect("redirected GET").status, 200);
    assert_everything(&first.requests()[0]);
    assert_eq!(second.requests().len(), 1);
    assert_only_harmless(&second.requests()[0]);
}

#[test]
fn another_host_gets_only_harmless_headers() {
    // The same listener under two names: only the host differs.
    let mut server = Server::bind();
    let target = format!("http://localhost:{}/end", server.port);
    server.start(None, move |path| match path {
        "/start" => redirect(301, &target),
        _ => reply(200, ""),
    });

    let response = UreqHttpClient::new().get(&server.url("/start"), &all_headers());

    assert_eq!(response.expect("redirected GET").status, 200);
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_everything(&requests[0]);
    assert_only_harmless(&requests[1]);
}

#[test]
fn a_redirect_back_does_not_bring_the_login_back() {
    let (mut first, mut second) = (Server::bind(), Server::bind());
    let there = second.url("/there");
    let back = format!("http://made:up@127.0.0.1:{}/back", first.port);
    first.start(None, move |path| match path {
        "/start" => redirect(307, &there),
        _ => reply(200, ""),
    });
    second.start(None, move |_| redirect(307, &back));

    let response = UreqHttpClient::new().get(&first.url("/start"), &all_headers());

    assert_eq!(response.expect("redirected GET").status, 200);
    assert_only_harmless(&second.requests()[0]);
    let requests = first.requests();
    assert_eq!(requests.len(), 2);
    assert_only_harmless(&requests[1]);
}

#[test]
fn a_body_never_goes_to_another_server() {
    for status in [301, 302, 303, 307, 308] {
        let (mut first, mut second) = (Server::bind(), Server::bind());
        let target = second.url("/end");
        first.start(None, move |_| redirect(status, &target));
        second.start(None, |_| reply(200, ""));
        let client = UreqHttpClient::new();
        let url = first.url("/start");

        let whole = error_text(client.post(&url, "text/x-test", &all_headers(), b"source"));
        let streamed = error_text(client.post_reader(
            &url,
            "text/x-test",
            &all_headers(),
            &mut &b"source"[..],
        ));

        for text in [whole, streamed] {
            assert!(text.contains("another server"), "{status}: {text}");
            assert!(
                text.contains(&format!("127.0.0.1:{}", second.port)),
                "the new server is not named: {text}"
            );
        }
        assert_eq!(first.requests().len(), 2);
        assert_eq!(second.requests(), Vec::<String>::new(), "{status}");
    }
}

/// A redirect within the first server can turn the request into a GET. The
/// answer to a request with a body must not come from another server even then.
#[test]
fn a_request_with_a_body_does_not_leave_its_server_in_two_steps() {
    let (mut first, mut second) = (Server::bind(), Server::bind());
    let target = second.url("/end");
    first.start(None, move |path| match path {
        "/start" => redirect(302, "/next"),
        "/same" => redirect(302, "/end"),
        "/end" => reply(200, ""),
        _ => redirect(302, &target),
    });
    second.start(None, |_| reply(200, ""));
    let client = UreqHttpClient::new();
    let whole = |path: &str| client.post(&first.url(path), "text/x-test", &[], b"source");
    let streamed =
        |path: &str| client.post_reader(&first.url(path), "text/x-test", &[], &mut &b"source"[..]);

    for text in [error_text(whole("/start")), error_text(streamed("/start"))] {
        assert!(text.contains("another server"), "{text}");
    }
    assert_eq!(second.requests(), Vec::<String>::new());
    for response in [whole("/same"), streamed("/same")] {
        assert_eq!(response.expect("the same server").status, 200);
    }
}

#[test]
fn a_streamed_body_that_would_be_needed_again_is_a_clear_error() {
    let mut server = Server::bind();
    server.start(None, |path| match path {
        "/start" => redirect(307, "/end"),
        _ => reply(200, ""),
    });

    let text = error_text(UreqHttpClient::new().post_reader(
        &server.url("/start"),
        "text/x-test",
        &[],
        &mut &b"source"[..],
    ));

    assert!(text.contains("can't be sent again"), "{text}");
    assert!(text.contains(&server.url("/end")), "{text}");
    assert_eq!(server.requests().len(), 1);
}

#[test]
fn a_redirect_target_is_read_as_the_address_it_means() {
    let next = |location: &str| {
        resolve_redirect_url("https://first.test/a/b?c", Some(location)).expect("target")
    };
    assert_eq!(next("//second.test/x"), "https://second.test/x");
    assert_eq!(next("http://second.test/x"), "http://second.test/x");
    assert_eq!(
        next("/x?to=http://y.test/"),
        "https://first.test/x?to=http://y.test/"
    );
    assert_eq!(next("x"), "https://first.test/a/x");
}

#[test]
fn a_relative_redirect_keeps_headers_and_body() {
    let mut server = Server::bind();
    server.start(None, |path| match path {
        "/repo/start" => redirect(307, "next"),
        "/repo/next" => redirect(307, "/end"),
        _ => reply(200, ""),
    });

    let response = UreqHttpClient::new().post(
        &server.url("/repo/start"),
        "text/x-test",
        &all_headers(),
        b"source",
    );

    assert_eq!(response.expect("redirected POST").status, 200);
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    for request in &requests {
        assert_everything(request);
        assert!(request.ends_with("source"));
    }
}

#[test]
fn a_login_in_the_address_stays_with_its_server() {
    let (mut first, mut second) = (Server::bind(), Server::bind());
    let elsewhere = format!("http://other:login@127.0.0.1:{}/end", second.port);
    first.start(None, move |path| match path {
        "/start" => redirect(302, "/same"),
        _ => redirect(302, &elsewhere),
    });
    let within = format!("http://other:login@127.0.0.1:{}/last", second.port);
    second.start(None, move |path| match path {
        "/end" => redirect(302, &within),
        _ => reply(200, ""),
    });

    let url = format!("http://made:up@127.0.0.1:{}/start", first.port);
    UreqHttpClient::new()
        .get(&url, &[])
        .expect("redirected GET");

    for request in first.requests() {
        assert!(request.contains("authorization: basic "), "{request}");
    }
    let requests = second.requests();
    assert_eq!(requests.len(), 2);
    for request in requests {
        assert!(!request.contains("authorization"), "{request}");
    }
}

#[test]
fn a_login_request_from_another_server_is_an_error_only_if_one_was_held_back() {
    let (mut first, mut second) = (Server::bind(), Server::bind());
    let target = second.url("/end");
    let same = first.url("/away");
    first.start(None, move |path| match path {
        "/same" => redirect(302, &same),
        _ => redirect(302, &target),
    });
    second.start(None, |_| reply(401, ""));
    let client = UreqHttpClient::new();
    let url = first.url("/start");

    let without = client.get(&url, &HARMLESS).expect("a plain 401");
    assert_eq!(without.status, 401);

    let text = error_text(client.get(&url, &PRIVATE));
    assert!(text.contains("was not sent there"), "{text}");
    assert!(text.contains(&format!("127.0.0.1:{}", second.port)));

    for path in ["/start", "/same"] {
        let login_url = first.url(path).replace("http://", "http://made:up@");
        let text = error_text(client.get(&login_url, &[]));
        assert!(text.contains("was not sent there"), "{text}");
    }
}

#[test]
fn errors_do_not_print_a_login_from_an_address() {
    let mut server = Server::bind();
    server.start(None, |path| match path {
        "/loop" => redirect(302, "/loop"),
        "/nowhere" => reply(302, ""),
        "/closed" => redirect(302, "http://made:up-secret@127.0.0.1:1/"),
        _ => redirect(307, "http://made:up-secret@localhost:1/"),
    });
    let client = UreqHttpClient::new();
    let url = |path: &str| format!("http://made:up-secret@127.0.0.1:{}{path}", server.port);

    let texts = [
        error_text(client.get(&url("/loop"), &[])),
        error_text(client.get(&url("/nowhere"), &[])),
        error_text(client.get(&url("/closed"), &[])),
        error_text(client.post(&url("/post"), "text/x-test", &[], b"source")),
        error_text(client.get("http://made:up-secret@127.0.0.1:1/", &[])),
        error_text(client.get("http://made:up-secret@bad host/", &[])),
    ];

    for text in texts {
        assert!(!text.contains("up-secret"), "{text}");
        assert!(text.starts_with("io error: HTTP request to "), "{text}");
    }
}

#[test]
fn the_same_server_is_the_same_scheme_host_and_port() {
    let same = |left: &str, right: &str| HttpOrigin::parse(left) == HttpOrigin::parse(right);
    assert!(same("https://Host.test/a", "HTTPS://host.test:443/b"));
    assert!(same("http://host.test/", "http://made:up@host.test:80/"));
    assert!(!same("https://host.test/", "http://host.test/"));
    assert!(!same("http://host.test:443/", "https://host.test/"));
    assert!(!same("https://host.test/", "https://host.test:8443/"));
    assert!(!same("https://host.test/", "https://host.test@other.test/"));
    assert!(!same("https://host.test/", "https://host.test.other.test/"));
}

#[cfg(feature = "tls-rustls")]
#[test]
fn another_scheme_gets_only_harmless_headers() {
    let (config, ca) = https_server_config();
    let client =
        UreqHttpClient::with_extra_ca_certificate_pem(ca.as_bytes()).expect("client with test CA");
    let (mut plain, mut secure) = (Server::bind(), Server::bind());
    let secure_url = |path: &str| format!("https://127.0.0.1:{}{path}", secure.port);
    let (to_secure, to_plain) = (secure_url("/end"), plain.url("/end"));
    let secure_start = secure_url("/start");
    plain.start(None, move |path| match path {
        "/start" => redirect(302, &to_secure),
        _ => reply(200, ""),
    });
    secure.start(Some(config), move |path| match path {
        "/start" => redirect(302, &to_plain),
        _ => reply(200, ""),
    });

    for (start, target, down) in [
        (plain.url("/start"), &secure, false),
        (secure_start, &plain, true),
    ] {
        let response = client.get(&start, &all_headers());
        assert_eq!(response.expect("redirected GET").status, 200);
        let requests = target.requests();
        let end = requests
            .iter()
            .find(|request| request.starts_with("get /end "))
            .expect("the redirect was followed");
        assert_only_harmless(end);
        let discovery = client.get_discovery(&start, &[]).expect("discovery");
        assert_eq!(discovery.left_https, down, "{start}");
    }
}

#[test]
fn discovery_says_where_the_answer_came_from() {
    let (mut first, mut second) = (Server::bind(), Server::bind());
    let (there, end) = (second.url("/there"), second.url("/end"));
    first.start(None, move |path| match path {
        "/away" => redirect(301, &there),
        "/same" => redirect(301, "/end"),
        _ => reply(200, ""),
    });
    second.start(None, |path| match path {
        "/there" => redirect(301, "/end"),
        _ => reply(401, ""),
    });
    let client = UreqHttpClient::new();
    let ask = |path: &str| {
        client
            .get_discovery(&first.url(path), &all_headers())
            .expect("discovery")
    };

    let plain = ask("/end");
    assert_eq!((plain.moved_to, plain.left_server), (None, false));
    let same = ask("/same");
    assert_eq!(
        (same.moved_to, same.left_server),
        (Some(first.url("/end")), false)
    );
    // Here a 401 is an answer: the caller can ask for a login of that server.
    let away = ask("/away");
    assert_eq!(away.response.status, 401);
    assert_eq!((away.moved_to, away.left_server), (Some(end), true));
    assert!(!away.left_https);
    for request in second.requests() {
        assert_only_harmless(&request);
    }
}

#[cfg(feature = "tls-rustls")]
fn https_server_config() -> (Arc<rustls::ServerConfig>, String) {
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

    let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).expect("CA parameters");
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let ca =
        rcgen::CertifiedIssuer::self_signed(ca_params, rcgen::KeyPair::generate().expect("CA key"))
            .expect("CA certificate");
    let key = rcgen::KeyPair::generate().expect("server key");
    let certificate = rcgen::CertificateParams::new(vec!["127.0.0.1".to_string()])
        .expect("server parameters")
        .signed_by(&key, &ca)
        .expect("server certificate");
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("TLS versions")
    .with_no_client_auth()
    .with_single_cert(
        vec![certificate.der().clone()],
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
    )
    .expect("server certificate chain");
    (Arc::new(config), ca.pem())
}
