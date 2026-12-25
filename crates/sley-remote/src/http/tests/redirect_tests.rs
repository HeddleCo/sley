//! Which address and which login the requests after a redirect use.

use super::*;
use std::cell::RefCell;

const OLD: &str = "http://old.test/repo.git/info/refs?service=git-upload-pack";
const NEW: &str = "https://new.test/moved.git/info/refs?service=git-upload-pack";

/// One scripted answer to the discovery request.
#[derive(Clone, Copy)]
struct Answer {
    status: u16,
    moved_to: Option<&'static str>,
    left_https: bool,
}

fn answer(status: u16) -> Answer {
    Answer {
        status,
        moved_to: None,
        left_https: false,
    }
}

fn moved(status: u16, to: &'static str) -> Answer {
    Answer {
        moved_to: Some(to),
        ..answer(status)
    }
}

struct Script {
    answers: RefCell<Vec<Answer>>,
    /// The address and login of every request.
    requests: RefCell<Vec<(String, Option<String>)>>,
}

impl Script {
    fn new(answers: &[Answer]) -> Self {
        Self {
            answers: RefCell::new(answers.iter().rev().copied().collect()),
            requests: RefCell::default(),
        }
    }
}

impl HttpClient for Script {
    fn get(&self, _url: &str, _headers: &[(&str, &str)]) -> Result<HttpResponse> {
        panic!("discovery must ask where the answer came from")
    }

    fn get_discovery(&self, url: &str, headers: &[(&str, &str)]) -> Result<HttpDiscovery> {
        let login = headers
            .iter()
            .find(|(name, _)| *name == "Authorization")
            .map(|(_, value)| value.to_string());
        self.requests.borrow_mut().push((url.to_string(), login));
        let answer = self.answers.borrow_mut().pop().expect("a scripted answer");
        let mut body = Vec::new();
        for line in [
            format!("# service={}\n", url.rsplit('=').next().unwrap_or_default()),
            String::new(),
            format!("{} refs/heads/main\0ofs-delta\n", "1".repeat(40)),
            String::new(),
        ] {
            let length = if line.is_empty() { 0 } else { line.len() + 4 };
            body.extend_from_slice(format!("{length:04x}{line}").as_bytes());
        }
        Ok(HttpDiscovery {
            response: HttpResponse {
                status: answer.status,
                content_type: Some(format!(
                    "application/x-{}-advertisement",
                    url.rsplit('=').next().unwrap_or_default()
                )),
                content_length: None,
                content_range: None,
                body: Box::new(std::io::Cursor::new(body)),
            },
            moved_to: answer.moved_to.map(str::to_string),
            left_server: answer.moved_to.is_some(),
            left_https: answer.left_https,
        })
    }

    fn post(
        &self,
        _url: &str,
        _content_type: &str,
        _headers: &[(&str, &str)],
        _body: &[u8],
    ) -> Result<HttpResponse> {
        panic!("a v0 advertisement needs no second request")
    }
}

/// A helper with a made-up login for every host, which notes what happens.
#[derive(Default)]
struct Helper(Vec<String>);

impl Helper {
    fn note(&mut self, what: &str, credential: &GitCredential) {
        let part = |value: &Option<String>| value.clone().unwrap_or_default();
        self.0.push(format!(
            "{what} {}://{}",
            part(&credential.protocol),
            part(&credential.host)
        ));
    }
}

impl CredentialProvider for Helper {
    fn fill(&mut self, mut request: GitCredential) -> Result<Option<GitCredential>> {
        self.note("fill", &request);
        assert_eq!(request.username, None, "a name went to another server");
        request.username = Some("made".into());
        request.password = request.host.clone();
        Ok(Some(request))
    }

    fn approve(&mut self, credential: &GitCredential) -> Result<()> {
        self.note("approve", credential);
        Ok(())
    }

    fn reject(&mut self, credential: &GitCredential) -> Result<()> {
        self.note("reject", credential);
        Ok(())
    }
}

fn discover(
    script: &Script,
    remote: &str,
    helper: &mut Helper,
) -> Result<(HttpServiceAdvertisements, HttpTarget)> {
    http_service_advertisements_with_target(
        script,
        &parse_remote_url(remote).expect("remote"),
        ObjectFormat::Sha1,
        GitService::UploadPack,
        helper,
        None,
    )
}

fn login_for(host: &str) -> Option<String> {
    let credential = GitCredential {
        username: Some("made".into()),
        password: Some(host.into()),
        ..GitCredential::default()
    };
    git_credential_basic_authorization(&credential).expect("header")
}

#[test]
fn a_moved_public_repository_is_used_at_its_new_address() {
    let script = Script::new(&[moved(200, NEW)]);
    let mut helper = Helper::default();

    let (found, target) =
        discover(&script, "http://old.test/repo.git", &mut helper).expect("discovery");

    assert_eq!(
        target.remote,
        parse_remote_url("https://new.test/moved.git").expect("new remote")
    );
    assert_eq!(found.set.refs.len(), 1);
    assert_eq!(script.requests.take(), [(OLD.to_string(), None)]);
    assert_eq!(helper.0, Vec::<String>::new());
}

#[test]
fn a_moved_repository_gets_only_a_login_of_its_own() {
    let script = Script::new(&[moved(401, NEW), answer(200)]);
    let mut helper = Helper::default();

    discover(&script, "http://made:up@old.test/repo.git", &mut helper).expect("discovery");

    let requests = script.requests.take();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].0, OLD);
    assert_eq!(requests[1], (NEW.to_string(), login_for("new.test")));
    assert_eq!(
        helper.0,
        ["fill https://new.test", "approve https://new.test"]
    );
}

#[test]
fn a_saved_login_is_discarded_only_when_its_own_server_refuses_it() {
    // The old server wants a login, then redirects; the new one refuses its own.
    let script = Script::new(&[answer(401), moved(401, NEW), answer(401)]);
    let mut helper = Helper::default();

    let result = discover(&script, "http://old.test/repo.git", &mut helper);

    assert!(result.is_err());
    let requests = script.requests.take();
    assert_eq!(requests[1], (OLD.to_string(), login_for("old.test")));
    assert_eq!(requests[2], (NEW.to_string(), login_for("new.test")));
    assert_eq!(
        helper.0,
        [
            "fill http://old.test",
            "fill https://new.test",
            "reject https://new.test"
        ]
    );
}

#[test]
fn from_https_down_to_http_no_login_is_asked_for() {
    let down = |status| Answer {
        left_https: true,
        ..moved(
            status,
            "http://new.test/moved.git/info/refs?service=git-upload-pack",
        )
    };
    let mut helper = Helper::default();

    let script = Script::new(&[down(401)]);
    let error = discover(&script, "https://old.test/repo.git", &mut helper)
        .expect_err("a login over http")
        .to_string();
    assert!(error.contains("http://new.test"), "{error}");
    assert_eq!(script.requests.take().len(), 1);

    // Back on https, but the address came over http.
    let script = Script::new(&[Answer {
        left_https: true,
        ..moved(401, NEW)
    }]);
    assert!(discover(&script, "https://old.test/repo.git", &mut helper).is_err());

    // Without a login it goes on, but a later request gets none either.
    let script = Script::new(&[down(200)]);
    let (_, target) =
        discover(&script, "https://old.test/repo.git", &mut helper).expect("discovery");
    let request = credential_request_for_url(&target.remote);
    assert!(target.credentials(&mut helper).fill(request).is_err());
    assert_eq!(helper.0, Vec::<String>::new());
}

#[test]
fn a_redirect_to_something_else_than_a_repository_is_an_error() {
    let script = Script::new(&[moved(200, "https://made:up@new.test/sign-in")]);

    let error = discover(&script, "http://old.test/repo.git", &mut Helper::default())
        .expect_err("not a repository")
        .to_string();

    assert!(error.contains("new.test/sign-in"), "{error}");
    assert!(!error.contains("made:up"), "{error}");
}

#[test]
fn servers_that_send_each_other_the_request_do_not_go_on_forever() {
    let script = Script::new(&[moved(401, NEW), moved(401, OLD), moved(401, NEW)]);
    let mut helper = Helper::default();

    let result = discover(&script, "http://old.test/repo.git", &mut helper);

    assert!(result.is_err());
    assert_eq!(script.requests.take().len(), 3);
    assert!(!helper.0.iter().any(|note| note.starts_with("reject")));
}

/// Nobody there to give a login.
struct Nobody;

impl CredentialProvider for Nobody {
    fn fill(&mut self, _request: GitCredential) -> Result<Option<GitCredential>> {
        Err(GitError::Command("unable to get password from user".into()))
    }

    fn approve(&mut self, _credential: &GitCredential) -> Result<()> {
        Ok(())
    }

    fn reject(&mut self, _credential: &GitCredential) -> Result<()> {
        Ok(())
    }
}

#[test]
fn a_redirected_401_says_that_the_login_was_held_back() {
    let ask = |remote: &str, credentials: &mut dyn CredentialProvider| {
        let script = Script::new(&[moved(401, NEW)]);
        http_service_advertisements(
            &script,
            &parse_remote_url(remote).expect("remote"),
            ObjectFormat::Sha1,
            GitService::UploadPack,
            credentials,
            None,
        )
        .expect_err("a 401")
        .to_string()
    };
    for credentials in [
        &mut crate::NoCredentials as &mut dyn CredentialProvider,
        &mut Nobody,
    ] {
        let error = ask("http://made:up@old.test/repo.git", credentials);
        assert!(error.contains("was not sent there"), "{error}");
        assert!(error.contains("https://new.test/moved.git"), "{error}");
        assert!(!error.contains("made:up"), "{error}");
        // Nothing was held back here.
        let error = ask("http://old.test/repo.git", credentials);
        assert!(!error.contains("was not sent there"), "{error}");
    }
}

#[test]
fn an_unencrypted_step_counts_when_the_redirects_end_where_they_began() {
    let there_and_back = |status| {
        Script::new(&[Answer {
            left_https: true,
            ..answer(status)
        }])
    };
    let mut helper = Helper::default();
    let remote = "https://old.test/repo.git";

    let (_, target) = discover(&there_and_back(200), remote, &mut helper).expect("discovery");
    assert!(target.refuse_unencrypted_push().is_err());
    assert!(discover(&there_and_back(401), remote, &mut helper).is_err());
    assert_eq!(helper.0, Vec::<String>::new());
}

/// A server that has moved: only its discovery answers, and names the new one.
struct Moved(GitHttpBackendClient);

impl HttpClient for Moved {
    fn get(&self, _url: &str, _headers: &[(&str, &str)]) -> Result<HttpResponse> {
        panic!("discovery must ask where the answer came from")
    }

    fn get_discovery(&self, url: &str, headers: &[(&str, &str)]) -> Result<HttpDiscovery> {
        let new = url.replace("http://old.test/", "http://example.test/");
        assert_ne!(new, url);
        Ok(HttpDiscovery {
            response: self.0.get(&new, headers)?,
            moved_to: Some(new),
            left_server: true,
            left_https: false,
        })
    }

    /// Fails for any other address than the new one.
    fn post(
        &self,
        url: &str,
        content_type: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Result<HttpResponse> {
        self.0.post(url, content_type, headers, body)
    }
}

#[test]
fn protocol_v2_requests_go_to_the_new_address() {
    let Some(executable) = git_http_backend_executable() else {
        eprintln!("skipping: git-http-backend unavailable");
        return;
    };
    let repository = real_fetch_repository(2);
    let client = Moved(GitHttpBackendClient {
        executable,
        project_root: repository.root.clone(),
        server_config: None,
        posted: Mutex::new(Vec::new()),
    });
    let tip = *repository.commits.last().expect("tip");

    let common = negotiate_only_http(
        &client,
        &parse_remote_url("http://old.test/repo.git").expect("remote"),
        ObjectFormat::Sha1,
        &[tip],
        &repository.root.join("work/.git"),
        &mut crate::NoCredentials,
        None,
    )
    .expect("negotiation with the new server");

    assert!(common.contains(&tip));
    // ls-refs and fetch.
    assert_eq!(client.0.posted.lock().expect("posted requests").len(), 2);
}

#[cfg(feature = "default-http-client")]
mod with_the_built_in_client {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::sync::Arc;

    /// A local server that keeps the head of every request.
    fn serve(
        answer: impl Fn(&str) -> String + Send + 'static,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let base = format!("http://{}", listener.local_addr().expect("address"));
        let heads = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&heads);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let head: String = BufReader::new(&stream)
                    .lines()
                    .map_while(std::io::Result::ok)
                    .take_while(|line| !line.is_empty())
                    .map(|line| line.to_ascii_lowercase() + "\n")
                    .collect();
                let reply = answer(&head);
                log.lock().expect("request log").push(head);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {reply}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
            }
        });
        (base, heads)
    }

    #[test]
    fn only_the_server_that_got_a_login_can_refuse_it() {
        let (second, seen) = serve(|_| "401 Test".into());
        let (first, _) = serve(move |head| {
            if head.starts_with("get /moved") && head.contains("authorization: ") {
                format!("302 Test\r\nLocation: {second}/repo.git")
            } else {
                "401 Test".into()
            }
        });
        let client = sley_transport::UreqHttpClient::new();
        let remote = parse_remote_url(&format!("{first}/repo.git")).expect("remote");
        let ask = |path: &str, helper: &mut Helper| {
            http_send_with_auth(&remote, helper, |auth| {
                client.get(&format!("{first}{path}"), &http_request_headers(auth, None))
            })
        };

        let mut helper = Helper::default();
        assert_eq!(ask("/repo.git", &mut helper).expect("a 401").status, 401);
        assert_eq!(
            helper.0,
            [format!("fill {first}"), format!("reject {first}")]
        );

        let mut helper = Helper::default();
        assert!(ask("/moved", &mut helper).is_err());
        assert_eq!(helper.0, [format!("fill {first}")]);
        let seen = seen.lock().expect("request log");
        assert_eq!(seen.len(), 1);
        assert!(!seen[0].contains("authorization"), "{}", seen[0]);
    }

    /// Bundles and packs often lie on another server than the repository.
    #[test]
    fn bundles_and_packs_are_downloaded_without_a_login() {
        let harmless = |head: &str| {
            for line in head.lines().skip(1) {
                let name = line.split(':').next().unwrap_or_default();
                let known = ["host", "user-agent", "accept", "accept-encoding", "range"];
                assert!(known.contains(&name), "{name} was sent:\n{head}");
            }
        };
        let (second, after) = serve(|_| "200 Test".into());
        let (first, before) = serve(move |_| format!("302 Test\r\nLocation: {second}/file"));
        let client = sley_transport::UreqHttpClient::new();
        let file = std::env::temp_dir().join(format!("sley-moved-bundle-{}", std::process::id()));

        for login in ["", "made:up@"] {
            let url = format!("{first}/file").replace("//", &format!("//{login}"));
            crate::bundle_uri::download_http_bundle_uri(&client, &url, &file).expect("bundle");
            client.get_packfile(&url).expect("pack");
        }
        let _ = std::fs::remove_file(&file);

        let before = before.lock().expect("request log");
        before[..before.len() / 2]
            .iter()
            .for_each(|head| harmless(head));
        let after = after.lock().expect("request log");
        assert!(after.len() >= 4);
        after.iter().for_each(|head| harmless(head));
    }
}

#[test]
fn a_push_never_goes_from_https_down_to_http() {
    let observe = |left_https| {
        let script = Script::new(&[Answer {
            left_https,
            ..moved(
                200,
                "http://new.test/moved.git/info/refs?service=git-receive-pack",
            )
        }]);
        crate::observe_http_receive_pack(
            crate::HttpReceivePackObservationRequest {
                policy: &Default::default(),
                remote_url: &parse_remote_url("https://old.test/repo.git").expect("remote"),
                format: ObjectFormat::Sha1,
                config: &GitConfig::default(),
            },
            &mut Helper::default(),
            Some(&script),
        )
        .err()
        .map(|error| error.to_string())
    };

    let stopped = observe(true).expect("the push must stop");
    assert!(stopped.contains("http://new.test"), "{stopped}");
    assert!(stopped.contains("nothing was pushed"), "{stopped}");
    assert_eq!(observe(false), None);
}
