use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::net::{TcpListener, UnixStream};

struct TestCredentials {
    allow_lease: AtomicBool,
    cached_rate: Option<u64>,
    on_routes: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
}
impl Credentials for TestCredentials {
    fn resolve(
        &self,
        alias: &str,
        agent: &str,
        purpose: &str,
    ) -> Result<InferenceProfile, catalog::ResolveError> {
        if alias == catalog::ALIAS && agent == "default" && purpose == "chat" {
            let mut profile = catalog::fixture_profile();
            profile.cached_prompt_micros_per_mtok = self.cached_rate;
            Ok(profile)
        } else if alias == "openai.coder" && agent == "coder" && purpose == "review" {
            Ok(catalog::fixture_profile_for(
                "openai.coder",
                "coder",
                "review",
            ))
        } else {
            Err(catalog::ResolveError::Denied)
        }
    }
    fn routes(&self) -> Vec<Value> {
        if let Some(hook) = self.on_routes.lock().unwrap().take() {
            hook();
        }
        vec![
            json!({"alias": catalog::ALIAS, "agent": "default", "purpose": "chat"}),
            json!({"alias": "openai.coder", "agent": "coder", "purpose": "review"}),
        ]
    }
    fn lease(&self, _: &InferenceProfile, _: Uuid) -> Result<ZeroizingString, String> {
        self.allow_lease
            .load(Ordering::SeqCst)
            .then(|| ZeroizingString::new("local-test-only".into()))
            .ok_or_else(|| "denied".into())
    }
}

struct Fixture {
    broker: Arc<Broker>,
    creds: Arc<TestCredentials>,
    upstream: TcpListener,
    scope: Value,
    id: String,
    _dir: tempfile::TempDir,
}
impl Fixture {
    async fn new() -> Self {
        Self::in_home(tempfile::tempdir().unwrap(), None).await
    }
    async fn in_home(home: tempfile::TempDir, cached_rate: Option<u64>) -> Self {
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dir = home.path().join("inference");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .unwrap();
        let creds = Arc::new(TestCredentials {
            cached_rate,
            allow_lease: AtomicBool::new(true),
            on_routes: std::sync::Mutex::default(),
        });
        let broker = Arc::new(Broker {
            epoch: Uuid::new_v4(),
            started: Instant::now(),
            entries: Mutex::default(),
            settlements: SettlementLedger::open(&dir).unwrap(),
            calls: Arc::new(Semaphore::new(INFLIGHT)),
            credentials: creds.clone(),
            client: upstream::client().unwrap(),
            endpoint: format!("http://{}/v1/responses", upstream.local_addr().unwrap()),
            pause: dir.join("paused"),
            stop: CancellationToken::new(),
        });
        let id = format!("{}.{}.{}", broker.epoch, 0, Uuid::new_v4());
        Self {
            broker,
            creds,
            upstream,
            scope: json!({"agent":"default","purpose":"chat","conversation":Uuid::new_v4(),"turn":Uuid::new_v4()}),
            id,
            _dir: home,
        }
    }
    fn call(&self, stream: bool) -> Value {
        json!({"deadline_ms":8000,"max_output_tokens":200,"stream":stream,"input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"private_prompt_marker"}]}]})
    }
    fn request(&self, op: &str, binding: Option<&Value>, call: Option<&Value>) -> Value {
        let mut v = json!({"op":op,"id":self.id,"scope":self.scope});
        if op == "admit" {
            v["alias"] = json!(catalog::ALIAS);
        }
        if let Some(binding) = binding {
            v["binding"] = binding.clone();
        }
        if let Some(call) = call {
            v["call"] = call.clone();
        }
        v
    }
    async fn open(&self, request: Value) -> BufReader<UnixStream> {
        let (client, server) = UnixStream::pair().unwrap();
        let broker = self.broker.clone();
        tokio::spawn(async move {
            broker.connection(server).await;
        });
        let mut socket = BufReader::new(client);
        frame(socket.get_mut(), &json!({"v":1,"request":request}))
            .await
            .unwrap();
        socket
    }
    async fn get(&self, r: Value) -> Value {
        line(&mut self.open(r).await).await
    }
    async fn admit(&self, call: &Value) -> Value {
        let r = self.get(self.request("admit", None, Some(call))).await;
        assert_eq!(r["state"], "admitted", "{r}");
        r["binding"].clone()
    }
    async fn received(&self) -> (tokio::net::TcpStream, Value) {
        let (s, _) = timeout(Duration::from_secs(3), self.upstream.accept())
            .await
            .unwrap()
            .unwrap();
        let mut rd = BufReader::new(s);
        let mut headers = String::new();
        loop {
            let mut l = String::new();
            rd.read_line(&mut l).await.unwrap();
            if l == "\r\n" {
                break;
            }
            headers.push_str(&l);
        }
        assert!(headers.starts_with("POST /v1/responses HTTP/1.1"));
        assert!(headers
            .to_ascii_lowercase()
            .contains("authorization: bearer local-test-only"));
        let n: usize = headers
            .to_ascii_lowercase()
            .lines()
            .find_map(|l| l.strip_prefix("content-length: "))
            .unwrap()
            .parse()
            .unwrap();
        let mut body = vec![0; n];
        rd.read_exact(&mut body).await.unwrap();
        (rd.into_inner(), serde_json::from_slice(&body).unwrap())
    }
}
async fn line(rd: &mut BufReader<UnixStream>) -> Value {
    let mut text = String::new();
    timeout(Duration::from_secs(4), rd.read_line(&mut text))
        .await
        .unwrap()
        .unwrap();
    serde_json::from_str(&text).unwrap()
}

fn broker_home() -> (tempfile::TempDir, MemoryServer, PathBuf) {
    // Keep the socket path within sockaddr_un even on macOS.
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let dir = home.path().join("inference");
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let server = MemoryServer::new_with_home_for_test(
        home.path().join("global.db"),
        None,
        home.path().to_owned(),
    )
    .unwrap();
    (home, server, dir.join("v1.sock"))
}

#[tokio::test]
async fn start_recovers_orphan_and_holds_home_lock_until_socket_cleanup() {
    let (home, server, path) = broker_home();
    drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
    let orphan = fs::symlink_metadata(&path).unwrap();
    let lock = path.with_file_name("v1.lock");
    fs::write(
        &lock,
        format!("pid=999999\ndev={}\nino={}\n", orphan.dev(), orphan.ino()),
    )
    .unwrap();
    fs::set_permissions(&lock, fs::Permissions::from_mode(0o600)).unwrap();
    let stop = CancellationToken::new();
    let task = start(home.path(), server.clone(), stop.clone()).unwrap();
    let live = fs::symlink_metadata(&path).unwrap();
    let err = start(home.path(), server, CancellationToken::new()).unwrap_err();
    assert_eq!(
        err.to_string(),
        "Another Tachi inference broker is already running in this Tachi home."
    );
    let lock_body = fs::read_to_string(&lock).unwrap();
    assert!(lock_body.contains(&format!("pid={}", std::process::id())));
    assert!(lock_body.contains(&format!("dev={}", live.dev())));
    assert!(lock_body.contains(&format!("ino={}", live.ino())));
    assert_eq!(fs::symlink_metadata(&path).unwrap().ino(), live.ino());
    UnixStream::connect(&path).await.unwrap();
    stop.cancel();
    task.await.unwrap();
    assert!(!path.try_exists().unwrap());
    assert_eq!(fs::metadata(&lock).unwrap().len(), 0);
}

#[tokio::test]
async fn start_refuses_unmanaged_orphan_socket_without_matching_lock_record() {
    let (home, server, path) = broker_home();
    drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
    let orphan = fs::symlink_metadata(&path).unwrap();
    let err = start(home.path(), server, CancellationToken::new()).unwrap_err();
    assert!(
        err.to_string()
            .contains("without matching home lock ownership"),
        "unexpected error: {err}"
    );
    assert_eq!(fs::symlink_metadata(&path).unwrap().ino(), orphan.ino());
}

#[tokio::test]
async fn start_refuses_hardlinked_lock_without_truncating_target() {
    let (home, server, path) = broker_home();
    let target = home.path().join("important.db");
    fs::write(&target, b"preserve-me").unwrap();
    let lock = path.with_file_name("v1.lock");
    fs::hard_link(&target, &lock).unwrap();
    let err = start(home.path(), server, CancellationToken::new()).unwrap_err();
    assert!(
        err.to_string().contains("single-link regular file"),
        "unexpected error: {err}"
    );
    assert_eq!(fs::read(&target).unwrap(), b"preserve-me");
}

#[tokio::test]
async fn start_preserves_live_listener_without_home_lock() {
    let (home, server, path) = broker_home();
    let _listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let live = fs::symlink_metadata(&path).unwrap();
    let err = start(home.path(), server, CancellationToken::new()).unwrap_err();
    assert_eq!(
        err.to_string(),
        "Inference socket already has an active listener."
    );
    assert_eq!(fs::symlink_metadata(&path).unwrap().ino(), live.ino());
    UnixStream::connect(&path).await.unwrap();
}

#[tokio::test]
async fn start_preserves_regular_file_and_symlink_at_socket_path() {
    let (home, server, path) = broker_home();
    fs::write(&path, b"keep").unwrap();
    assert!(start(home.path(), server.clone(), CancellationToken::new()).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"keep");
    let target = home.path().join("target-file");
    fs::rename(&path, &target).unwrap();
    std::os::unix::fs::symlink(&target, &path).unwrap();
    assert!(start(home.path(), server, CancellationToken::new()).is_err());
    assert_eq!(fs::read_link(&path).unwrap(), target);
    assert_eq!(fs::read(&target).unwrap(), b"keep");
}

#[tokio::test]
async fn hello_samples_drain_after_blocked_routes() {
    let f = Fixture::new().await;
    let call = f.call(false);
    let binding = f.admit(&call).await;
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let (release, resume) = tokio::sync::oneshot::channel();
    *f.creds.on_routes.lock().unwrap() = Some(Box::new(move || {
        entered.send(()).unwrap();
        resume.blocking_recv().unwrap();
    }));
    let mut hello = f.open(json!({"op":"hello"})).await;
    timeout(Duration::from_secs(3), waiting)
        .await
        .unwrap()
        .unwrap();
    let mut invoking = f
        .open(f.request("invoke", Some(&binding), Some(&call)))
        .await;
    let (_upstream, _) = f.received().await;
    assert_eq!(
        f.get(f.request("receipt", Some(&binding), None)).await["state"],
        "running"
    );
    fs::write(&f.broker.pause, []).unwrap();
    release.send(()).unwrap();
    let snapshot = line(&mut hello).await;
    assert_eq!(snapshot["paused"], true);
    assert_eq!(snapshot["active"], 1);
    f.get(f.request("cancel", Some(&binding), None)).await;
    assert_eq!(line(&mut invoking).await["state"], "cancelled");
}

#[tokio::test]
async fn duplicate_admit_binds_alias_without_mutating_or_sending() {
    let f = Fixture::new().await;
    let request = f.request("admit", None, Some(&f.call(false)));
    let receipt = f.get(request.clone()).await;
    assert_eq!(receipt["state"], "admitted");
    assert!(receipt["binding"].is_string());
    assert_eq!(f.get(request.clone()).await, receipt);
    let mut conflict = request.clone();
    conflict["alias"] = json!("openai.coder");
    assert_eq!(f.get(conflict.clone()).await["error"], "id_conflict");
    conflict["scope"]["agent"] = json!("coder");
    assert_eq!(f.get(conflict).await["error"], "scope_denied");
    assert_eq!(f.get(request).await, receipt);
    assert!(timeout(Duration::from_millis(50), f.upstream.accept())
        .await
        .is_err());
}

#[tokio::test]
async fn retired_call_budget_refuses_before_admission_or_invoke() {
    let f = Fixture::new().await;
    let call = f.call(false);
    let mut legacy = call.clone();
    legacy["budget_micros"] = json!(100_000_000);
    let refused = f.get(f.request("admit", None, Some(&legacy))).await;
    assert_eq!(refused["error"], "call_budget_retired");
    assert!(f.broker.entries.lock().await.is_empty());

    let binding = f.admit(&call).await;
    let refused = f
        .get(f.request("invoke", Some(&binding), Some(&legacy)))
        .await;
    assert_eq!(refused["error"], "call_budget_retired");
    let receipt = f.get(f.request("receipt", Some(&binding), None)).await;
    assert_eq!(receipt["state"], "admitted");
    assert!(receipt["attempt"].is_null());
    assert!(timeout(Duration::from_millis(50), f.upstream.accept())
        .await
        .is_err());
}

#[tokio::test]
async fn denied_and_revoked_routes_never_reach_the_fixture() {
    let f = Fixture::new().await;
    let call = f.call(false);
    let mut wrong = f.request("admit", None, Some(&call));
    wrong["alias"] = json!("arbitrary");
    assert_eq!(f.get(wrong).await["error"], "route_denied");
    let mut wrong_scope = f.request("admit", None, Some(&call));
    wrong_scope["scope"]["agent"] = json!("coder");
    wrong_scope["scope"]["purpose"] = json!("review");
    assert_eq!(f.get(wrong_scope).await["error"], "route_denied");
    let mut scoped_admit = f.request("admit", None, Some(&call));
    scoped_admit["id"] = json!(format!("{}.{}.{}", f.broker.epoch, 0, Uuid::new_v4()));
    scoped_admit["alias"] = json!("openai.coder");
    scoped_admit["scope"]["agent"] = json!("coder");
    scoped_admit["scope"]["purpose"] = json!("review");
    let scoped_receipt = f.get(scoped_admit).await;
    assert_eq!(scoped_receipt["state"], "admitted", "{scoped_receipt}");
    assert_eq!(scoped_receipt["alias"], "openai.coder");
    let hello = f.get(json!({"op": "hello"})).await;
    assert_eq!(hello["routes"].as_array().unwrap().len(), 2);
    let mut injected = call.clone();
    injected["url"] = json!("http://different.invalid");
    assert_eq!(
        f.get(f.request("admit", None, Some(&injected))).await["error"],
        "invalid_request"
    );
    let binding = f.admit(&call).await;
    let mut changed = call.clone();
    changed["instructions"] = json!("different");
    assert_eq!(
        f.get(f.request("invoke", Some(&binding), Some(&changed)))
            .await["error"],
        "id_conflict"
    );
    for op in ["receipt", "cancel", "invoke"] {
        let mut wrong = f.request(op, Some(&binding), (op == "invoke").then_some(&call));
        wrong["scope"]["conversation"] = json!(Uuid::new_v4());
        assert_eq!(f.get(wrong).await["error"], "binding_denied");
    }
    f.creds.allow_lease.store(false, Ordering::SeqCst);
    let receipt = f
        .get(f.request("invoke", Some(&binding), Some(&call)))
        .await;
    assert_eq!(receipt["state"], "credential_denied");
    assert!(receipt["attempt"].is_null());
    assert!(timeout(Duration::from_millis(50), f.upstream.accept())
        .await
        .is_err());
}
#[tokio::test]
async fn pause_allows_receipts_and_scoped_cancel_closes_only_its_upstream() {
    let f = Fixture::new().await;
    let call = f.call(true);
    let binding = f.admit(&call).await;
    let mut second = f.request("admit", None, Some(&call));
    let second_id = format!("{}.{}.{}", f.broker.epoch, 0, Uuid::new_v4());
    second["id"] = json!(second_id);
    let waiting = f.get(second).await["binding"].clone();
    let mut invoking = f
        .open(f.request("invoke", Some(&binding), Some(&call)))
        .await;
    let (mut upstream, body) = f.received().await;
    assert_eq!(body["model"], "fixture-model");
    assert_eq!(body["store"], false);
    fs::write(&f.broker.pause, []).unwrap();
    let mut denied = f.request("invoke", Some(&waiting), Some(&call));
    denied["id"] = json!(second_id);
    assert_eq!(f.get(denied).await["state"], "admission_paused");
    let in_flight = f
        .get(f.request("invoke", Some(&binding), Some(&call)))
        .await;
    assert_eq!(in_flight["state"], "running");
    let _ = f.get(f.request("cancel", Some(&binding), None)).await;
    let end = line(&mut invoking).await;
    assert_eq!(end["state"], "cancelled");
    assert!(end["usage"].is_null());
    let mut buf = [0];
    assert_eq!(
        timeout(Duration::from_secs(2), upstream.read(&mut buf))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    assert_eq!(f.get(f.request("receipt", Some(&binding), None)).await, end);
    assert_eq!(end["attempt"], in_flight["attempt"]);
    assert!(!end.to_string().contains("private_prompt_marker"));
    assert!(timeout(Duration::from_millis(50), f.upstream.accept())
        .await
        .is_err());
}
#[tokio::test]
async fn responses_tools_usage_and_partial_stream_do_not_replay() {
    for mode in ["stream", "json", "partial", "401", "429"] {
        let f = Fixture::new().await;
        let mut call = f.call(mode != "json");
        call["tools"] = json!([{"type":"function","name":"weather","description":"","parameters":{"type":"object"},"strict":false}]);
        let binding = f.admit(&call).await;
        let mut client = f
            .open(f.request("invoke", Some(&binding), Some(&call)))
            .await;
        let (mut upstream, body) = f.received().await;
        assert_eq!(body["parallel_tool_calls"], true);
        let response = json!({"model":"fixture-model","status":"completed","usage":{"input_tokens":7,"output_tokens":3},"output":[{"type":"function_call","name":"weather","call_id":"c1","arguments":"{}"}]});
        let msg=match mode{
            "json"=>format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",response.to_string().len(),response),
            "stream"|"partial"=>{
                let mut lines="data: {\"type\":\"response.created\",\"response\":{\"model\":\"fixture-model\"}}\n\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"天气\"}\r\n\r\n".to_string();
                if mode=="stream"{lines.push_str(&format!("data: {}\n\n",json!({"type":"response.completed","response":response})));}
                format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{lines}",lines.len())
            }
            _=>format!("HTTP/1.1 {mode} Error\r\nContent-Length: 20\r\nRetry-After: 6\r\n\r\nprivate_error_marker"),
        };
        upstream.write_all(msg.as_bytes()).await.unwrap();
        drop(upstream);
        if matches!(mode, "stream" | "partial") {
            assert_eq!(line(&mut client).await["delta"], "天气");
        }
        if matches!(mode, "stream" | "json") {
            assert_eq!(line(&mut client).await["output"][0]["call_id"], "c1");
        }
        let end = line(&mut client).await;
        if matches!(mode, "stream" | "json") {
            assert_eq!(end["state"], "completed");
            assert_eq!(end["usage"]["cost_micros"], 10);
            assert!(end["usage"].get("cached_input_tokens").is_none());
            assert!(end["usage"].get("reasoning_tokens").is_none());
            assert!(end["pricing"]
                .get("cached_prompt_micros_per_mtok")
                .is_none());
        } else {
            assert_eq!(end["state"], "outcome_unknown");
            assert!(end["usage"].is_null());
        }
        if mode == "429" {
            assert_eq!(end["retry_after_secs"], 6);
        }
        assert!(!end.to_string().contains("private_"));
        let ledger = fs::read_to_string(f._dir.path().join("inference/settlements.jsonl")).unwrap();
        assert!(!ledger.contains("private_"));
        assert!(!ledger.contains("weather"));
        assert_eq!(
            f.get(f.request("invoke", Some(&binding), Some(&call)))
                .await,
            end
        );
        assert!(timeout(Duration::from_millis(40), f.upstream.accept())
            .await
            .is_err());
    }
}

#[tokio::test]
async fn saturation_preserves_control_and_deadlines_release_the_provider_socket() {
    let f = Fixture::new().await;
    let call = f.call(false);
    let mut running = Vec::new();
    for _ in 0..INFLIGHT {
        let mut admit = f.request("admit", None, Some(&call));
        let id = format!("{}.0.{}", f.broker.epoch, Uuid::new_v4());
        admit["id"] = json!(id);
        let binding = f.get(admit).await["binding"].clone();
        let mut invoke = f.request("invoke", Some(&binding), Some(&call));
        invoke["id"] = json!(id);
        let client = f.open(invoke).await;
        let (upstream, _) = f.received().await;
        running.push((client, upstream));
    }
    let mut short = call.clone();
    short["deadline_ms"] = json!(350);
    let binding = f.admit(&short).await;
    let invoke = f.request("invoke", Some(&binding), Some(&short));
    assert_eq!(f.get(invoke.clone()).await["error"], "saturated");
    assert_eq!(f.get(json!({"op":"hello"})).await["active"], INFLIGHT);
    let (client, mut dropped) = running.pop().unwrap();
    drop(client);
    let mut byte = [0];
    assert_eq!(
        timeout(Duration::from_secs(2), dropped.read(&mut byte))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    let mut client = f.open(invoke).await;
    let (mut upstream, _) = f.received().await;
    let end = line(&mut client).await;
    assert_eq!(end["detail"], "deadline");
    assert!(end["attempt"].is_string());
    assert_eq!(
        timeout(Duration::from_secs(2), upstream.read(&mut byte))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    assert_eq!(f.get(json!({"op":"hello"})).await["active"], INFLIGHT - 1);
}

#[tokio::test]
async fn oversized_provider_event_preserves_an_unknown_receipt_and_never_retries() {
    let f = Fixture::new().await;
    let call = f.call(true);
    let binding = f.admit(&call).await;
    let mut client = f
        .open(f.request("invoke", Some(&binding), Some(&call)))
        .await;
    let (mut upstream, _) = f.received().await;
    upstream
        .write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 100000\r\n\r\n",
        )
        .await
        .unwrap();
    upstream.write_all(&vec![b'x'; 65 * 1024]).await.unwrap();
    let end = line(&mut client).await;
    assert_eq!(end["detail"], "event_limit");
    assert_eq!(
        f.get(f.request("invoke", Some(&binding), Some(&call)))
            .await,
        end
    );
    assert!(timeout(Duration::from_millis(50), f.upstream.accept())
        .await
        .is_err());
}

#[tokio::test]
async fn interrupted_delivery_preserves_known_settlement_on_a_new_connection() {
    interrupted_delivery(false).await;
}

#[tokio::test]
async fn drain_and_receipt_remain_available_during_an_expiring_delivery() {
    interrupted_delivery(true).await;
}

async fn interrupted_delivery(expire: bool) {
    let f = Fixture::new().await;
    let call = f.call(false);
    let binding = f.admit(&call).await;
    let request = f.request("invoke", Some(&binding), Some(&call));
    let broker = f.broker.clone();
    let (socket, mut receiver) = tokio::io::duplex(8);
    let task = tokio::spawn(async move {
        broker.connection(socket).await;
    });
    frame(&mut receiver, &json!({"v":1,"request":request}))
        .await
        .unwrap();
    let (mut upstream, _) = f.received().await;
    let body=json!({"status":"completed","model":"fixture-model","usage":{"input_tokens":7,"output_tokens":3},
        "output":[{"type":"message","content":[{"type":"output_text","text":"full output exceeds eight bytes"}]}]}).to_string();
    upstream
        .write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut one = [0];
    receiver.read_exact(&mut one).await.unwrap();
    assert_eq!(f.get(json!({"op":"hello"})).await["active"], 1);
    if expire {
        // Hold this delivery across ID expiration and trigger the admission sweep.
        f.broker
            .entries
            .lock()
            .await
            .get_mut(&f.id)
            .unwrap()
            .expires = 0;
        let mut other = f.request("admit", None, Some(&call));
        other["id"] = json!(format!("{}.0.{}", f.broker.epoch, Uuid::new_v4()));
        assert_eq!(f.get(other).await["state"], "admitted");
    }
    let pending = f.get(f.request("receipt", Some(&binding), None)).await;
    assert_eq!(pending["delivery"], "pending");
    assert_eq!(pending["usage"]["cost_micros"], 10);
    f.get(f.request("cancel", Some(&binding), None)).await;
    task.await.unwrap();
    let mut partial = vec![one[0]];
    receiver.read_to_end(&mut partial).await.unwrap();
    assert!(!partial.contains(&b'\n'));
    assert!(b"{\"output\":[".starts_with(&partial), "{partial:?}");
    assert_eq!(f.get(json!({"op":"hello"})).await["active"], 0);
    let end = f.get(f.request("receipt", Some(&binding), None)).await;
    if expire {
        assert_eq!(end["error"], "binding_denied");
        return;
    }
    let duplicate = f
        .get(f.request("invoke", Some(&binding), Some(&call)))
        .await;
    assert_eq!(duplicate, end);
    assert!(timeout(Duration::from_millis(50), f.upstream.accept())
        .await
        .is_err());
    assert_eq!(end["provider_state"], "completed");
    assert_eq!(end["delivery"], "interrupted");
    let records = crate::history::settlements::read_existing(f._dir.path()).unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].receipt, end);
    assert_eq!(end["served_model"], "fixture-model");
    assert_eq!(end["usage"], pending["usage"]);
}

#[test]
fn reasoning_limits_are_opt_in_and_cached_charge_rounds_once() {
    let mut call = json!({"deadline_ms":60000,"max_output_tokens":8192,"stream":false,
        "input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"hello"}]}]});
    let body = |value: &Value| {
        serde_json::from_value::<Call>(value.clone())
            .unwrap()
            .body("fixture")
    };
    assert!(body(&call).unwrap().get("reasoning").is_none());
    for (key, limit) in [("deadline_ms", 60000), ("max_output_tokens", 8192)] {
        call[key] = json!(limit + 1);
        assert_eq!(body(&call), Err("unsupported_request"));
        call[key] = json!(limit);
    }
    call["reasoning"] = json!({"effort":"medium"});
    call["deadline_ms"] = json!(300000);
    call["max_output_tokens"] = json!(32768);
    assert_eq!(body(&call).unwrap()["reasoning"], call["reasoning"]);
    call["temperature"] = json!(0.0);
    assert_eq!(body(&call), Err("unsupported_request"));
    assert_eq!(
        wire::charge_with_cached(2, 1, 1, 400_000, Some(100_000), 500_000),
        Some(1)
    );
    assert_eq!(
        wire::charge_with_cached(2, 9, 0, 1_000_000, Some(0), 1),
        Some(0)
    );
    assert_eq!(
        wire::charge_with_cached(2, 1, 0, 1_000_000, None, 1),
        Some(2)
    );
    assert_eq!(
        wire::charge_with_cached(u64::MAX, 1, u64::MAX, u64::MAX, None, u64::MAX),
        None
    );
}

async fn send_json(upstream: &mut tokio::net::TcpStream, response: &Value) {
    let body = response.to_string();
    upstream
        .write_all(
            format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn reasoning_only_when_requested_and_cached_tokens_are_discounted() {
    for (opt_in, stream) in [(false, false), (true, false), (true, true)] {
        let f = Fixture::in_home(tempfile::tempdir().unwrap(), Some(250_000)).await;
        let hello = f.get(json!({"op":"hello"})).await;
        assert!(hello["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("reasoning")));
        assert_eq!(
            hello["reasoning_limits"],
            json!({"output_tokens":32768,"deadline_ms":300000,"idle_ms":120000})
        );
        let mut call = f.call(stream);
        call["instructions"] = json!("private_instructions");
        if opt_in {
            call["reasoning"] = json!({"effort":"medium"});
            call["deadline_ms"] = json!(300000);
            call["max_output_tokens"] = json!(32768);
        }
        let binding = f.admit(&call).await;
        let mut client = f
            .open(f.request("invoke", Some(&binding), Some(&call)))
            .await;
        let (mut upstream, body) = f.received().await;
        assert_eq!(body.get("reasoning"), call.get("reasoning"));
        assert_eq!(body["store"], false);
        let response = json!({"model":"fixture-model","status":"completed",
            "usage":{"input_tokens":10,"output_tokens":5,"input_tokens_details":{"cached_tokens":8},"output_tokens_details":{"reasoning_tokens":3}},
            "output":[{"type":"reasoning","summary":"private_reasoning"},{"type":"message","content":[{"type":"output_text","text":"private_completion"}]}]});
        if stream {
            let created = json!({"type":"response.created","response":{"model":"fixture-model"}});
            let terminal = json!({"type":"response.completed","response":response});
            let events = format!("data: {created}\n\ndata: {terminal}\n\n");
            upstream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{events}", events.len()).as_bytes()).await.unwrap();
        } else {
            send_json(&mut upstream, &response).await;
        }
        if opt_in {
            assert_eq!(
                line(&mut client).await,
                json!({"output":[{"type":"output_text","text":"private_completion"}]})
            );
        }
        let end = line(&mut client).await;
        assert_eq!(
            end["state"],
            if opt_in {
                "completed"
            } else {
                "protocol_error"
            }
        );
        if !opt_in {
            assert_eq!(end["detail"], "unsupported_output");
        }
        assert_eq!(end["pricing"]["cached_prompt_micros_per_mtok"], 250_000);
        assert_eq!(
            end["usage"],
            json!({"input_tokens":10,"output_tokens":5,"cached_input_tokens":8,"reasoning_tokens":3,"cost_micros":9})
        );
        let ledger = fs::read_to_string(f._dir.path().join("inference/settlements.jsonl")).unwrap();
        for secret in [
            "private_",
            "fixture-account",
            "fixture-ref",
            "local-test-only",
        ] {
            assert!(!ledger.contains(secret));
        }
    }
}

#[tokio::test]
async fn evicted_receipts_remain_scoped_until_restart_and_history_survives() {
    use crate::history::settlements::load_deduplicated_settlements;
    let mut f = Fixture::new().await;
    let call = f.call(false);
    let first = f.id.clone();
    let mut receipt = Value::Null;
    let response = json!({"model":"fixture-model","status":"completed","output":[],"usage":{"input_tokens":1,"output_tokens":1}});
    for n in 0..=MAX_RECEIPTS {
        if n > 0 {
            f.id = format!("{}.0.{}", f.broker.epoch, Uuid::new_v4());
        }
        let binding = f.admit(&call).await;
        let mut client = f
            .open(f.request("invoke", Some(&binding), Some(&call)))
            .await;
        let (mut upstream, _) = f.received().await;
        send_json(&mut upstream, &response).await;
        assert_eq!(line(&mut client).await["output"], json!([]));
        let end = line(&mut client).await;
        assert_eq!(end["state"], "completed");
        assert_eq!(end["delivery"], "written");
        if n == 0 {
            receipt = end;
        }
    }
    f.id = first;
    assert!(!f.broker.entries.lock().await.contains_key(&f.id));
    let binding = &receipt["binding"];
    let admit = f.request("admit", None, Some(&call));
    let bound = f.request("receipt", Some(binding), None);
    let invoke = f.request("invoke", Some(binding), Some(&call));
    for req in [
        admit.clone(),
        bound.clone(),
        invoke.clone(),
        f.request("cancel", Some(binding), None),
    ] {
        assert_eq!(f.get(req).await, receipt);
    }
    let mut wrong = admit.clone();
    wrong["scope"]["turn"] = json!(Uuid::new_v4());
    assert_eq!(f.get(wrong).await["error"], "scope_denied");
    let mut wrong = admit.clone();
    wrong["alias"] = json!("openai.coder");
    assert_eq!(f.get(wrong).await["error"], "id_conflict");
    let mut wrong = bound.clone();
    wrong["binding"] = json!(Uuid::new_v4());
    assert_eq!(f.get(wrong).await["error"], "binding_denied");
    let mut wrong = invoke;
    wrong["call"]["instructions"] = json!("different");
    assert_eq!(f.get(wrong).await["error"], "id_conflict");
    let Fixture { _dir: home, .. } = f;
    let restarted = Fixture::in_home(home, None).await;
    assert_eq!(restarted.get(bound).await["error"], "binding_denied");
    assert_eq!(restarted.get(admit).await["error"], "expired_id");
    let records = load_deduplicated_settlements(restarted._dir.path()).unwrap();
    assert_eq!(records.len(), MAX_RECEIPTS + 1);
    assert_eq!(records[0].receipt, receipt);
    let path = restarted._dir.path().join("inference/settlements.jsonl");
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    assert!(!fs::read_to_string(path)
        .unwrap()
        .contains("private_prompt_marker"));
}
