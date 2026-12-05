use super::*;
use crate::fetch::tests::default_options;
use crate::{FetchOptions, FetchRequest, FetchServices, FetchSource};
use sley_formats::Bundle;
use sley_fsck::{FsckConfigKind, FsckPolicy};
use sley_odb::ObjectWriter;
use sley_protocol::{PktLineFrame, write_pkt_line_frame, write_pkt_line_payload};
use std::fmt::Write;
use std::fs;
use std::net::TcpListener;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

const FORMAT: ObjectFormat = ObjectFormat::Sha1;
const TRACKING: &str = "refs/remotes/origin/main";
const BLOB_FILTER: &str = "blob:limit=2m";

#[derive(Clone, Copy)]
enum ClientKind {
    Full,
    Shallow,
    Promisor,
}

struct ThinFetchFixture {
    root: tempfile::TempDir,
    client: PathBuf,
    server_config: PathBuf,
    before: Vec<PathBuf>,
    tip: ObjectId,
    base_blob: ObjectId,
    missing_blob: Option<ObjectId>,
}

impl ThinFetchFixture {
    fn new(kind: ClientKind) -> Self {
        let root = tempfile::tempdir().expect("thin fetch fixture");
        let seed = root.path().join("seed");
        let server = root.path().join("repo.git");
        let client = root.path().join("client");
        let server_url = format!("file://{}", server.display());
        run_git(oracle(root.path()), &["init", "-q", "-b", "main", "seed"]);

        fs::write(seed.join("old.txt"), b"only in the first commit\n").expect("old blob");
        run_git(oracle(root.path()), &["-C", "seed", "add", "old.txt"]);
        run_git(
            oracle(root.path()),
            &["-C", "seed", "commit", "-qm", "root"],
        );
        let old_blob = rev_parse(&seed, "HEAD:old.txt");
        fs::remove_file(seed.join("old.txt")).expect("remove old blob from tip");
        let mut body = String::new();
        for number in 1..=60_000 {
            writeln!(&mut body, "line number {number}").expect("fixture line");
        }
        fs::write(seed.join("big.txt"), &body).expect("base blob");
        fs::write(seed.join("promised.txt"), vec![b'x'; 3 * 1024 * 1024]).expect("large blob");
        run_git(oracle(root.path()), &["-C", "seed", "add", "-A"]);
        run_git(
            oracle(root.path()),
            &["-C", "seed", "commit", "-qm", "base"],
        );
        let base_blob = rev_parse(&seed, "HEAD:big.txt");
        let promised_blob = rev_parse(&seed, "HEAD:promised.txt");

        run_git(
            oracle(root.path()),
            &["clone", "-q", "--bare", "seed", "repo.git"],
        );
        run_git(
            oracle(root.path()),
            &["-C", "repo.git", "config", "uploadpack.allowFilter", "true"],
        );
        let mut clone = vec!["clone", "-q", "--no-checkout"];
        match kind {
            ClientKind::Full => {}
            ClientKind::Shallow => clone.push("--depth=1"),
            ClientKind::Promisor => clone.extend(["--filter", BLOB_FILTER]),
        }
        clone.extend([&server_url, "client"]);
        run_git(oracle(root.path()), &clone);
        let database = FileObjectDatabase::from_git_dir(client.join(".git"), FORMAT);
        assert!(database.contains(&base_blob).expect("base blob lookup"));
        let missing_blob = match kind {
            ClientKind::Full => None,
            ClientKind::Shallow => {
                assert!(client.join(".git/shallow").is_file());
                Some(old_blob)
            }
            ClientKind::Promisor => Some(promised_blob),
        };
        if let Some(missing) = missing_blob {
            assert!(!database.contains(&missing).expect("missing blob lookup"));
        }

        let body = body.replace("line number 30000\n", "line number 30000 EDITED\n");
        fs::write(seed.join("big.txt"), body).expect("updated blob");
        run_git(
            oracle(root.path()),
            &["-C", "seed", "commit", "-qam", "edit"],
        );
        run_git(
            oracle(root.path()),
            &["-C", "seed", "push", "-q", &server_url, "main"],
        );
        let tip = rev_parse(&seed, "HEAD");

        // Git honors packObjectsHook only from protected config. Capture the
        // exact wire pack and arguments without modifying the pack producer.
        let server_config = root.path().join("server.gitconfig");
        let hook = root.path().join("capture.sh");
        fs::write(
            &hook,
            "capture=$(dirname \"$0\")\nprintf '%s\\n' \"$@\" > \"$capture/sent.args\"\n\"$@\" > \"$capture/sent.pack\" || exit $?\ncat \"$capture/sent.pack\"\n",
        )
        .expect("write capture hook");
        fs::write(
            &server_config,
            format!(
                "[uploadpack]\n\tpackObjectsHook = sh '{}'\n",
                hook.display()
            ),
        )
        .expect("write server config");

        let before = pack_files(&client);
        Self {
            root,
            client,
            server_config,
            before,
            tip,
            base_blob,
            missing_blob,
        }
    }

    fn fetch(
        &self,
        source: FetchSource,
        options: FetchOptions,
        client: Option<&dyn HttpClient>,
    ) -> Result<crate::FetchOutcome> {
        let git_dir = self.client.join(".git");
        let config = GitConfig::read(git_dir.join("config")).expect("client config");
        let validation =
            FsckPolicy::from_config(&config, FsckConfigKind::Fetch, FORMAT, &git_dir, false)
                .expect("fetch validation");
        crate::fetch_with_http_client(
            FetchRequest {
                git_dir: &git_dir,
                format: FORMAT,
                config: &config,
                remote_name: "origin",
                source: &source,
                refspecs: &[],
                options: &options,
                validation: Some(&validation),
            },
            FetchServices {
                credentials: &mut crate::NoCredentials,
                progress: &mut crate::SilentProgress,
                ref_hook: None,
                cancel: CancelFlag::never_dyn(),
            },
            client,
        )
    }

    fn assert_sent_thin_pack(&self) {
        let args =
            fs::read_to_string(self.root.path().join("sent.args")).expect("pack-objects arguments");
        assert!(args.lines().any(|arg| arg == "--thin"), "{args}");
        let pack = fs::read(self.root.path().join("sent.pack")).expect("captured pack");
        self.assert_external_base(&pack);
    }

    fn assert_external_base(&self, pack: &[u8]) {
        let empty = self.root.path().join("empty.git");
        run_git(
            oracle(self.root.path()),
            &["init", "-q", "--bare", "empty.git"],
        );
        fs::write(empty.join("sent.pack"), pack).expect("write pack for Git oracle");
        let received = oracle(&empty)
            .args(["index-pack", "sent.pack"])
            .output()
            .expect("index sent pack");
        let diagnostic = String::from_utf8_lossy(&received.stderr);
        assert!(
            !received.status.success() && diagnostic.contains("unresolved delta"),
            "{diagnostic}"
        );

        // Resolving with just the blob from the client before the fetch also
        // proves the server never depended on a shallow or promised-missing base.
        let base = EncodedObject::new(
            ObjectType::Blob,
            git_command(
                &self.root.path().join("seed"),
                &["cat-file", "blob", &self.base_blob.to_hex()],
            ),
        );
        assert_eq!(base.object_id(FORMAT).expect("base id"), self.base_blob);
        let mut used_bases = Vec::new();
        sley_pack::PackIndex::write_v2_for_pack_with_base(pack, FORMAT, |oid| {
            used_bases.push(*oid);
            Ok((*oid == self.base_blob).then(|| base.clone()))
        })
        .expect("sent pack must resolve using only the existing base blob");
        assert_eq!(used_bases, vec![self.base_blob]);
        eprintln!(
            "wire index-pack refused with {diagnostic:?}; external base {}",
            self.base_blob
        );
    }

    fn assert_installed(&self, promisor: bool) {
        assert_eq!(rev_parse(&self.client, TRACKING), self.tip);
        if let Some(missing) = self.missing_blob {
            let database = FileObjectDatabase::from_git_dir(self.client.join(".git"), FORMAT);
            assert!(!database.contains(&missing).expect("missing blob lookup"));
        }
        let installed: Vec<_> = pack_files(&self.client)
            .into_iter()
            .filter(|path| !self.before.contains(path))
            .collect();
        let indexes: Vec<_> = installed
            .iter()
            .filter(|path| path.extension().is_some_and(|ext| ext == "idx"))
            .collect();
        let [index] = indexes.as_slice() else {
            panic!("expected one newly installed pack index, found {installed:?}");
        };
        assert!(installed.contains(&index.with_extension("pack")));
        assert_eq!(installed.len(), if promisor { 3 } else { 2 });
        if promisor {
            assert!(installed.contains(&index.with_extension("promisor")));
        }
        run_git(
            oracle(&self.client),
            &["verify-pack", index.to_str().expect("index path")],
        );
        run_git(oracle(&self.client), &["fsck", "--full"]);
        let blob = run_git(
            oracle(&self.client),
            &["show", &format!("{TRACKING}:big.txt")],
        );
        assert!(
            blob.windows(b"30000 EDITED".len())
                .any(|window| window == b"30000 EDITED")
        );
        eprintln!("git verify-pack and git fsck --full exit 0");
    }

    fn assert_refused_cleanly(&self) {
        assert_eq!(
            rev_parse(&self.client, TRACKING),
            rev_parse(&self.client, "HEAD")
        );
        assert_eq!(pack_files(&self.client), self.before);
        run_git(oracle(&self.client), &["fsck", "--full"]);
        eprintln!("ref and pack directory unchanged; git fsck --full exit 0");
    }
}

fn oracle(cwd: &Path) -> Command {
    let mut git = Command::new("git");
    git.current_dir(cwd)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "A U Thor")
        .env("GIT_AUTHOR_EMAIL", "author@example.com")
        .env("GIT_COMMITTER_NAME", "C O Mitter")
        .env("GIT_COMMITTER_EMAIL", "committer@example.com")
        .env("GIT_NO_LAZY_FETCH", "1");
    git
}

fn run_git(mut git: Command, args: &[&str]) -> Vec<u8> {
    let Output {
        status,
        stdout,
        stderr,
    } = git.args(args).output().expect("run Git oracle");
    assert!(
        status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&stderr)
    );
    stdout
}

fn rev_parse(repo: &Path, name: &str) -> ObjectId {
    let output = run_git(oracle(repo), &["rev-parse", name]);
    ObjectId::from_hex(
        FORMAT,
        std::str::from_utf8(&output).expect("Git oid").trim(),
    )
    .expect("object ID")
}

fn pack_files(repo: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<_> = fs::read_dir(repo.join(".git/objects/pack"))
        .expect("read client's pack directory")
        .map(|entry| entry.expect("pack directory entry").path())
        .collect();
    paths.sort();
    paths
}

fn fetch_http(kind: ClientKind, options: FetchOptions) {
    let fixture = ThinFetchFixture::new(kind);
    let client = GitHttpBackendClient {
        executable: git_http_backend_executable().expect("Git oracle must ship git-http-backend"),
        project_root: fixture.root.path().into(),
        server_config: Some(fixture.server_config.clone()),
        posted: Mutex::new(Vec::new()),
    };
    let source =
        FetchSource::Http(parse_remote_url("http://example.test/repo.git").expect("HTTP URL"));
    let result = fixture.fetch(source, options, Some(&client));
    let requests = client.take_posted_fetches();
    assert!(!requests.is_empty() && requests.iter().all(|request| request.thin_pack));
    fixture.assert_sent_thin_pack();
    if result.is_err() {
        fixture.assert_refused_cleanly();
    }
    result.expect("incremental HTTP v2 fetch must install the completed pack");
    fixture.assert_installed(matches!(kind, ClientKind::Promisor));
}

#[test]
fn network_thin_pack_http_v2() {
    fetch_http(ClientKind::Full, default_options());
}

#[test]
fn network_thin_pack_http_v2_shallow() {
    fetch_http(
        ClientKind::Shallow,
        FetchOptions {
            depth: Some(2),
            ..default_options()
        },
    );
}

#[test]
fn network_thin_pack_http_v2_promisor() {
    fetch_http(
        ClientKind::Promisor,
        FetchOptions {
            filter: Some(sley_odb::PackObjectFilter::BlobLimit(2 * 1024 * 1024)),
            ..default_options()
        },
    );
}

#[test]
fn network_thin_pack_git_daemon_v2() {
    let fixture = ThinFetchFixture::new(ClientKind::Full);
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind Git daemon");
    let remote = parse_remote_url(&format!(
        "git://{}/repo.git",
        listener.local_addr().expect("daemon address")
    ))
    .expect("native Git URL");
    let config = fixture.server_config.clone();
    let root = fixture.root.path().to_path_buf();
    let server = std::thread::spawn(move || {
        // One discovery connection and one fetch connection. inetd mode lets
        // the fixture own the listening socket from the moment it binds.
        for _ in 0..2 {
            let (socket, _) = listener.accept().expect("accept Git connection");
            let input = OwnedFd::from(socket.try_clone().expect("duplicate Git socket"));
            let output = OwnedFd::from(socket);
            let status = oracle(&root)
                .args(["daemon", "--inetd", "--export-all"])
                .arg(format!("--base-path={}", root.display()))
                .env("GIT_CONFIG_GLOBAL", &config)
                .env("GIT_TRACE_PACKET", root.join("daemon.trace"))
                .stdin(Stdio::from(input))
                .stdout(Stdio::from(output))
                .status()
                .expect("run Git daemon");
            assert!(status.success(), "git daemon: {status}");
        }
    });
    let result = fixture.fetch(
        FetchSource::Git {
            remote,
            protocol_v2: true,
        },
        default_options(),
        None,
    );
    fixture.assert_sent_thin_pack();
    server.join().expect("Git daemon completed");
    let trace = fs::read_to_string(fixture.root.path().join("daemon.trace")).expect("packet trace");
    assert!(
        trace.contains("> version 2") && trace.contains("< thin-pack"),
        "{trace}"
    );
    if result.is_err() {
        fixture.assert_refused_cleanly();
    }
    result.expect("incremental git:// v2 fetch must install the completed pack");
    fixture.assert_installed(false);
}

#[test]
fn network_thin_pack_bundle_uri_prerequisites() {
    let fixture = ThinFetchFixture::new(ClientKind::Full);
    let seed = fixture.root.path().join("seed");
    let base = rev_parse(&seed, "main~1");
    run_git(oracle(&seed), &["branch", "bundle-base", "main~1"]);
    run_git(
        oracle(&seed),
        &["bundle", "create", "base.bundle", "bundle-base"],
    );
    run_git(
        oracle(&seed),
        &["bundle", "create", "range.bundle", "main~1..main"],
    );
    let range = fs::read(seed.join("range.bundle")).expect("read range bundle");
    let range_bundle = Bundle::parse_standalone(&range).expect("parse range bundle");
    assert_eq!(range_bundle.prerequisites[0].oid, base);
    fixture.assert_external_base(&range_bundle.pack);

    run_git(
        oracle(fixture.root.path()),
        &["init", "-q", "--bare", "bundles.git"],
    );
    let destination = fixture.root.path().join("bundles.git");
    let db = FileObjectDatabase::from_git_dir(&destination, FORMAT);
    assert!(
        !db.contains(&base)
            .expect("prerequisite lookup before prefetch")
    );
    assert!(
        !db.contains(&fixture.base_blob)
            .expect("delta base lookup before prefetch")
    );
    let client = BundleUriClient {
        bundles: [
            (RANGE_BUNDLE_URI, range),
            (
                BASE_BUNDLE_URI,
                fs::read(seed.join("base.bundle")).expect("read base bundle"),
            ),
        ],
        downloads: Mutex::new(Vec::new()),
    };
    let remote = parse_remote_url("http://example.test/repo.git").expect("HTTP remote");
    let handshake = TransportHandshake {
        protocol: ProtocolVersion::V2,
        capabilities: vec![Capability {
            name: "bundle-uri".into(),
            value: None,
        }],
    };
    let list = crate::http_remote_bundle_uri_list(
        &client,
        &remote,
        &handshake,
        &mut crate::NoCredentials,
        None,
    )
    .expect("discover advertised bundles");
    crate::prefetch_advertised_bundle_uris_with_client(&client, &destination, FORMAT, &list)
        .expect("prefetch the advertised bundles");

    assert_eq!(
        *client.downloads.lock().expect("bundle downloads"),
        [RANGE_BUNDLE_URI, BASE_BUNDLE_URI]
    );
    assert_eq!(
        rev_parse(&destination, "refs/bundles/heads/bundle-base"),
        base
    );
    let range_ref = "refs/bundles/heads/main";
    assert_eq!(rev_parse(&destination, range_ref), fixture.tip);
    let indexes: Vec<_> = fs::read_dir(destination.join("objects/pack"))
        .expect("read installed bundle packs")
        .map(|entry| entry.expect("pack directory entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "idx"))
        .collect();
    assert_eq!(indexes.len(), 2);
    for index in indexes {
        run_git(
            oracle(&destination),
            &["verify-pack", index.to_str().expect("index path")],
        );
    }
    run_git(oracle(&destination), &["fsck", "--full"]);
    eprintln!("range downloaded first; base and range refs installed; git fsck --full exit 0");
}

const RANGE_BUNDLE_URI: &str = "http://example.test/range.bundle";
const BASE_BUNDLE_URI: &str = "http://example.test/base.bundle";

struct BundleUriClient {
    bundles: [(&'static str, Vec<u8>); 2],
    downloads: Mutex<Vec<&'static str>>,
}

impl HttpClient for BundleUriClient {
    fn get(&self, url: &str, _headers: &[(&str, &str)]) -> Result<HttpResponse> {
        let (uri, bundle) = self
            .bundles
            .iter()
            .find(|(uri, _)| *uri == url)
            .unwrap_or_else(|| panic!("unexpected bundle request: {url}"));
        self.downloads.lock().expect("bundle downloads").push(uri);
        Ok(HttpResponse {
            status: 200,
            content_type: None,
            content_length: Some(bundle.len() as u64),
            content_range: None,
            body: Box::new(std::io::Cursor::new(bundle.clone())),
        })
    }

    fn post(
        &self,
        url: &str,
        _content_type: &str,
        _headers: &[(&str, &str)],
        mut body: &[u8],
    ) -> Result<HttpResponse> {
        assert_eq!(url, "http://example.test/repo.git/git-upload-pack");
        let request = read_protocol_v2_command_request(&mut body)?;
        assert_eq!(request.command, "bundle-uri");
        let mut response = Vec::new();
        for line in [
            "bundle.version=1".to_owned(),
            "bundle.mode=all".to_owned(),
            "bundle.heuristic=creationToken".to_owned(),
            format!("bundle.base.uri={BASE_BUNDLE_URI}"),
            "bundle.base.creationtoken=1".to_owned(),
            format!("bundle.range.uri={RANGE_BUNDLE_URI}"),
            "bundle.range.creationtoken=2".to_owned(),
        ] {
            write_pkt_line_payload(&mut response, line.as_bytes())?;
        }
        write_pkt_line_frame(&mut response, &PktLineFrame::Flush)?;
        Ok(HttpResponse {
            status: 200,
            content_type: Some("application/x-git-upload-pack-result".into()),
            content_length: Some(response.len() as u64),
            content_range: None,
            body: Box::new(std::io::Cursor::new(response)),
        })
    }
}

#[test]
fn network_thin_pack_packfile_uri() {
    let root = tempfile::tempdir().expect("URI pack fixture");
    let db = FileObjectDatabase::from_git_dir(root.path(), FORMAT);
    let base = EncodedObject::new(ObjectType::Blob, vec![b'a'; 4096]);
    let base_oid = db.write_object(base.clone()).expect("write external base");
    let mut target = base.clone();
    target.body[2048] = b'b';
    let target_oid = target.object_id(FORMAT).expect("target oid");
    let uri_pack = PackFile::write_thin(
        &[target],
        FORMAT,
        std::collections::HashMap::from([(base_oid, base)]),
    )
    .expect("write thin URI pack");
    assert!(PackFile::parse(&uri_pack.pack, FORMAT).is_err());

    let (inline_oid, inline_pack) = one_object_pack(b"inline object\n");
    let mut inline_sideband = vec![1];
    inline_sideband.extend_from_slice(&inline_pack.pack);
    let response = fetch_response(
        &[
            ProtocolV2FetchResponseSection::PackfileUris(vec![ProtocolV2FetchPackfileUri {
                pack_hash: uri_pack.checksum,
                uri: "https://cdn.example.invalid/thin.pack".into(),
            }]),
            ProtocolV2FetchResponseSection::Packfile(vec![inline_sideband]),
        ],
        false,
    );
    let client = ScriptedFetchClient::new(vec![response]).with_packfile(uri_pack.pack);
    let remote = parse_remote_url("http://example.invalid/repo.git").expect("remote");
    install_fetch_pack_via_http_protocol_v2_fetch(
        &crate::RemotePolicy::default(),
        packfile_uri_request(&client, root.path(), &remote, inline_oid),
        &packfile_uri_handshake(),
        &mut crate::NoCredentials,
        &mut crate::SilentProgress,
        CancelFlag::never(),
    )
    .expect("install the completed packfile URI download");
    let database = FileObjectDatabase::from_git_dir(root.path(), FORMAT);
    assert!(
        database
            .contains(&target_oid)
            .expect("downloaded object lookup")
    );
    let pack_dir = root.path().join("objects/pack");
    let packs: Vec<_> = fs::read_dir(pack_dir)
        .expect("URI pack directory")
        .map(|entry| entry.expect("pack entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "idx"))
        .collect();
    assert_eq!(packs.len(), 2);
    for index in packs {
        run_git(
            oracle(root.path()),
            &["verify-pack", index.to_str().expect("index path")],
        );
    }
}
