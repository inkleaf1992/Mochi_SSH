use crossbeam_channel::{unbounded, Receiver};
use mochi_ssh_core::agent::AgentService;
use mochi_ssh_core::mcp::McpServer;
use mochi_ssh_core::store::Credentials;
use mochi_ssh_core::{ForwardRequest, Interaction, Prompt, SshService, Store, TerminalSize};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
    path::PathBuf,
    process::{Child, ChildStdout, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

struct Fixture {
    child: Child,
    output: BufReader<ChildStdout>,
    info: Value,
}
impl Fixture {
    fn start() -> Self {
        Self::with_key_type(false)
    }
    fn with_key_type(ed25519: bool) -> Self {
        if ed25519 {
            Self::with_args(&["--ed25519"])
        } else {
            Self::with_args(&[])
        }
    }
    fn with_args(args: &[&str]) -> Self {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/rust-fixture.js");
        let mut command = Command::new("node");
        command.arg(path);
        for arg in args {
            command.arg(arg);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("Node.js and npm ci are required");
        let mut output = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        let info = serde_json::from_str(&line).expect("fixture did not return startup metadata");
        Self {
            child,
            output,
            info,
        }
    }
    fn profile(&self) -> Value {
        json!({"host":"127.0.0.1","port":self.info["port"],"username":"test","auth":"password"})
    }
    fn stats(&mut self) -> Value {
        self.child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"stats\n")
            .unwrap();
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.child.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(path) = self.info["keyPath"]
            .as_str()
            .and_then(|p| std::path::Path::new(p).parent())
        {
            let _ = fs::remove_dir_all(path);
        }
    }
}
struct TestInteraction {
    trust: bool,
    prompts: AtomicUsize,
}
impl Interaction for TestInteraction {
    fn confirm_host(&self, _: &str, _: &str, _: &AtomicBool) -> anyhow::Result<bool> {
        Ok(self.trust)
    }
    fn keyboard(
        &self,
        _: &str,
        _: &str,
        _: &str,
        prompts: Vec<Prompt>,
        _: &AtomicBool,
    ) -> anyhow::Result<Option<Vec<String>>> {
        self.prompts.fetch_add(1, Ordering::Relaxed);
        Ok(Some(vec!["123456".into(); prompts.len()]))
    }
}
fn service(
    trust: bool,
) -> (
    tempfile::TempDir,
    Arc<Mutex<Store>>,
    SshService,
    Receiver<Value>,
    Arc<TestInteraction>,
) {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Mutex::new(Store::open(dir.path()).unwrap()));
    let (tx, rx) = unbounded();
    let interaction = Arc::new(TestInteraction {
        trust,
        prompts: AtomicUsize::new(0),
    });
    let ssh = SshService::new(
        store.clone(),
        Arc::new(move |event| {
            let _ = tx.send(event);
        }),
        interaction.clone(),
    );
    (dir, store, ssh, rx, interaction)
}
fn wait(rx: &Receiver<Value>, test: impl Fn(&Value) -> bool) -> Value {
    let start = Instant::now();
    let mut seen = Vec::new();
    while start.elapsed() < Duration::from_secs(15) {
        if let Ok(event) = rx.recv_timeout(Duration::from_millis(100)) {
            if test(&event) {
                return event;
            }
            assert_ne!(event["type"], "error", "SSH error: {event}");
            seen.push(event);
        }
    }
    panic!("Timed out waiting for event; received {seen:?}")
}
fn wait_text(rx: &Receiver<Value>, expected: &str) {
    let mut output = String::new();
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(15) {
        if let Ok(e) = rx.recv_timeout(Duration::from_millis(100)) {
            assert_ne!(e["type"], "error", "{e}");
            if e["type"] == "data" {
                output.push_str(e["data"].as_str().unwrap());
                if output.contains(expected) {
                    return;
                }
            }
        }
    }
    panic!("Missing terminal text {expected:?}; received {output:?}")
}

// Scripted local model: tests exercise HTTP + tool history without paid APIs.
fn model_fixture(responses: Vec<Value>) -> (String, Receiver<Value>, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}/v1", listener.local_addr().unwrap());
    let (tx, rx) = unbounded();
    let thread = std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        for response in responses {
            let started = Instant::now();
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && started.elapsed() < Duration::from_secs(30) =>
                    {
                        std::thread::sleep(Duration::from_millis(10))
                    }
                    Err(error) => panic!("model accept failed: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&stream);
            let mut length = 0;
            let mut first = true;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if first {
                    assert!(line.starts_with("POST /v1/chat/completions "));
                    first = false;
                }
                if line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse::<usize>().unwrap();
                    }
                }
                assert!(!line.is_empty());
            }
            assert!(length < 1_000_000);
            let mut body = vec![0u8; length];
            reader.read_exact(&mut body).unwrap();
            tx.send(serde_json::from_slice(&body).unwrap()).unwrap();
            let bytes = response.to_string();
            write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",bytes.len(),bytes).unwrap();
        }
    });
    (address, rx, thread)
}

#[test]
fn model_protocol_errors_and_temporary_key_lifecycle() {
    let (_directory, store, ssh, _events, _) = service(true);
    let (url, requests, thread) = model_fixture(vec![
        json!({"choices":[{"message":{"content":"","tool_calls":[{"id":"unknown","type":"function","function":{"name":"ssh_exec","arguments":"{}"}}]}}]}),
        json!({"choices":[]}),
        json!({"choices":[{"message":{"content":"valid reply"}}]}),
    ]);
    let agent = AgentService::new(store, Arc::new(ssh)).unwrap();
    agent
        .configure(&json!({"baseUrl":url,"model":"test","models":["test","test-2"],"apiKey":"fake-only","remember":false}))
        .unwrap();
    agent
        .configure(&json!({"baseUrl":url,"model":"test-2","models":["test","test-2"],"apiKey":"","remember":false}))
        .unwrap();
    assert_eq!(agent.settings()["hasKey"], true);
    assert!(agent
        .chat("home", &json!({"text":"one","mode":"chat"}))
        .is_err());
    requests.recv().unwrap();
    assert!(agent
        .chat("home", &json!({"text":"two","mode":"chat"}))
        .is_err());
    requests.recv().unwrap();
    assert_eq!(
        agent
            .chat(
                "home",
                &json!({"text":"three","mode":"chat","model":"test-2"})
            )
            .unwrap()["text"],
        "valid reply"
    );
    let request = requests.recv().unwrap();
    // Failed responses do not corrupt committed conversation history.
    assert_eq!(request["messages"].as_array().unwrap().len(), 2);
    assert_eq!(request["model"], "test-2");
    agent.configure(&json!({"baseUrl":"https://example.com/v1","model":"test","apiKey":"","remember":false})).unwrap();
    assert_eq!(agent.settings()["hasKey"], false);
    assert!(agent.chat("invalid-id", &json!({"text":"test"})).is_err());
    thread.join().unwrap();
}

#[test]
fn imported_skill_is_applied_only_when_selected() {
    let (_directory, store, ssh, _events, _) = service(true);
    let (url, requests, thread) = model_fixture(vec![
        json!({"choices":[{"message":{"content":"skill applied"}}]}),
    ]);
    let agent = AgentService::new(store, Arc::new(ssh)).unwrap();
    agent
        .configure(&json!({
            "baseUrl":url,"model":"test","apiKey":"fake-only","remember":false,
            "skills":[{"name":"triage","content":"Check service status before logs."}]
        }))
        .unwrap();
    agent
        .chat(
            "home",
            &json!({"text":"help","mode":"chat","skills":["triage"]}),
        )
        .unwrap();
    let request = requests.recv().unwrap();
    assert!(request["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("Check service status before logs."));
    thread.join().unwrap();
}

#[test]
fn agent_fetches_models_with_temporary_api_key() {
    let (_directory, store, ssh, _events, _) = service(true);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}/v1", listener.local_addr().unwrap());
    let thread = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut headers = String::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" {
                break;
            }
            headers.push_str(&line);
        }
        assert!(headers.starts_with("GET /v1/models "));
        assert!(headers
            .to_ascii_lowercase()
            .contains("authorization: bearer one-time-key"));
        let body = json!({"data":[{"id":"model-a"},{"id":"model-b"},{"id":"model-a"}]}).to_string();
        write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).unwrap();
    });
    let agent = AgentService::new(store, Arc::new(ssh)).unwrap();
    assert_eq!(
        agent
            .models(&json!({"baseUrl":address,"apiKey":"one-time-key"}))
            .unwrap(),
        json!({"models":["model-a","model-b"]})
    );
    thread.join().unwrap();
}

#[test]
#[ignore = "requires npm ci and local SSH/model fixtures"]
fn agent_permissions_gate_automatic_execution_and_preserve_results() {
    let mut fixture = Fixture::start();
    let (_directory, store, ssh, events, _) = service(true);
    let ssh = Arc::new(ssh);
    let id = ssh
        .connect(
            &fixture.profile(),
            "test-secret".into(),
            TerminalSize::default(),
        )
        .unwrap();
    wait(&events, |event| {
        event["id"] == id && event["type"] == "connected"
    });
    let tool = |command: &str| json!({"choices":[{"message":{"role":"assistant","content":"提交当前任务的命令。","tool_calls":[{"id":"permission-call","type":"function","function":{"name":"ssh_exec","arguments":json!({"command":command,"reason":"处理当前服务器任务"}).to_string()}}]}}]});
    let read = tool("uptime");
    let change = tool("apt update");
    let answer = json!({"choices":[{"message":{"role":"assistant","content":"任务结束。"}}]});
    let (url, requests, thread) = model_fixture(vec![
        read.clone(),
        change.clone(),
        answer.clone(),
        change.clone(),
        answer.clone(),
        read.clone(),
        read,
        change,
        json!({"choices":[]}),
        answer,
    ]);
    let agent = AgentService::new(store, ssh).unwrap();
    agent
        .configure(&json!({"baseUrl":url,"model":"test","remember":false}))
        .unwrap();
    let first = agent
        .chat(&id, &json!({"text":"检查后更新软件索引","mode":"assist"}))
        .unwrap();
    requests.recv().unwrap();
    assert_eq!(first["pending"]["automatic"], true);
    assert!(fixture.stats()["commands"].as_array().unwrap().is_empty());
    let token = first["pending"]["token"].as_str().unwrap();
    assert!(agent.advance(&id, "wrong-token").is_err());
    assert!(agent
        .advance(&uuid::Uuid::new_v4().to_string(), token)
        .is_err());
    let next = agent.advance(&id, token).unwrap();
    requests.recv().unwrap();
    assert_eq!(next["result"]["stdout"], "ok: uptime\r\n");
    assert!(next["approval"].as_str().unwrap().contains("只读检查"));
    assert_eq!(next["pending"]["command"], "apt update");
    assert_eq!(next["pending"]["automatic"], false);
    let mutation_token = next["pending"]["token"].as_str().unwrap();
    assert!(
        agent.advance(&id, mutation_token).is_err(),
        "automatic IPC cannot bypass a manual decision"
    );
    assert!(
        agent
            .chat(&id, &json!({"text":"切到完全掌控","mode":"full"}))
            .is_err(),
        "pending decisions cannot be escalated by a new chat"
    );
    assert_eq!(fixture.stats()["commands"], json!(["uptime"]));
    let done = agent.resolve(&id, mutation_token, true).unwrap();
    requests.recv().unwrap();
    assert!(done["pending"].is_null());
    assert!(done["approval"].as_str().unwrap().contains("用户"));
    assert!(agent.advance(&id, token).is_err());
    assert!(agent.resolve(&id, mutation_token, true).is_err());
    let full = agent
        .chat(&id, &json!({"text":"更新软件索引","mode":"full"}))
        .unwrap();
    let request = requests.recv().unwrap();
    assert!(request["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("不需要逐条确认"));
    assert_eq!(full["pending"]["automatic"], true);
    let done = agent
        .advance(&id, full["pending"]["token"].as_str().unwrap())
        .unwrap();
    requests.recv().unwrap();
    assert!(done["approval"].as_str().unwrap().contains("完全掌控"));
    let manual = agent
        .chat(&id, &json!({"text":"检查运行时间","mode":"approve"}))
        .unwrap();
    requests.recv().unwrap();
    assert_eq!(manual["pending"]["automatic"], false);
    let token = manual["pending"]["token"].as_str().unwrap();
    assert!(
        agent.advance(&id, token).is_err(),
        "manual mode never permits automatic execution"
    );
    agent.resolve(&id, token, false).unwrap();
    let stopped = agent
        .chat(&id, &json!({"text":"检查运行时间","mode":"assist"}))
        .unwrap();
    requests.recv().unwrap();
    agent.stop(&id);
    let stopped = agent
        .advance(&id, stopped["pending"]["token"].as_str().unwrap())
        .unwrap();
    assert_eq!(stopped["result"]["denied"], true);
    assert_eq!(
        fixture.stats()["commands"],
        json!(["uptime", "apt update", "apt update"])
    );
    let failure = agent
        .chat(&id, &json!({"text":"更新软件索引","mode":"full"}))
        .unwrap();
    requests.recv().unwrap();
    let token = failure["pending"]["token"].as_str().unwrap();
    let failure = agent.advance(&id, token).unwrap();
    requests.recv().unwrap();
    assert_eq!(failure["result"]["stdout"], "ok: apt update\r\n");
    assert!(failure["pending"].is_null());
    assert!(failure["text"].as_str().unwrap().contains("后续分析失败"));
    assert!(agent.advance(&id, token).is_err());
    assert_eq!(
        fixture.stats()["commands"],
        json!(["uptime", "apt update", "apt update", "apt update"])
    );
    let no_ssh = agent
        .chat("home", &json!({"text":"更新软件索引","mode":"full"}))
        .unwrap();
    assert!(no_ssh["pending"].is_null());
    assert!(requests.recv().unwrap().get("tools").is_none());
    thread.join().unwrap();
}

#[test]
#[ignore = "requires npm ci and local SSH/model fixtures"]
fn agent_assisted_mode_routes_chat_and_confirmed_operations() {
    let mut fixture = Fixture::start();
    let (_directory, store, ssh, events, _) = service(true);
    let ssh = Arc::new(ssh);
    let id = ssh
        .connect(
            &fixture.profile(),
            "test-secret".into(),
            TerminalSize::default(),
        )
        .unwrap();
    wait(&events, |event| {
        event["id"] == id && event["type"] == "connected"
    });
    let answer =
        json!({"choices":[{"message":{"role":"assistant","content":"这是聊天或分析建议。"}}]});
    let tool = json!({"choices":[{"message":{"role":"assistant","content":"需要检查当前服务器，等待确认。","tool_calls":[{"id":"auto-call","type":"function","function":{"name":"ssh_exec","arguments":"{\"command\":\"echo agent-check\",\"reason\":\"检查远端输出\"}"}}]}}]});
    let (url, requests, thread) = model_fixture(vec![
        answer.clone(),
        answer.clone(),
        tool.clone(),
        answer.clone(),
        tool.clone(),
        tool,
        answer.clone(),
        answer,
    ]);
    let agent = AgentService::new(store, ssh).unwrap();
    agent
        .configure(&json!({"baseUrl":url,"model":"test","remember":false}))
        .unwrap();
    for chat_id in ["home".to_owned(), uuid::Uuid::new_v4().to_string()] {
        let response = agent
            .chat(
                &chat_id,
                &json!({"text":"帮我分析这个问题","mode":"assist"}),
            )
            .unwrap();
        assert_eq!(response["mode"], "chat");
        assert!(response["pending"].is_null());
        let request = requests.recv().unwrap();
        assert!(request.get("tools").is_none());
        assert!(request["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("没有可用的 SSH"));
    }
    // Even an unexpected tool response cannot create a command without a connection.
    assert!(agent
        .chat("home", &json!({"text":"检查服务器","mode":"assist"}))
        .is_err());
    requests.recv().unwrap();
    let chat = agent
        .chat(
            &id,
            &json!({"text":"解释 systemctl 的作用，不要执行","mode":"assist"}),
        )
        .unwrap();
    assert_eq!(chat["mode"], "chat");
    assert!(chat["pending"].is_null());
    let request = requests.recv().unwrap();
    assert_eq!(request["tool_choice"], "auto");
    assert_eq!(request["tools"][0]["function"]["name"], "ssh_exec");
    assert!(request["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("不要先在聊天中询问是否执行"));
    assert!(request["tools"][0]["function"]["description"]
        .as_str()
        .unwrap()
        .contains("由后台按照当前权限模式"));
    assert!(request["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("任务明确时直接调用"));
    assert!(fixture.stats()["commands"].as_array().unwrap().is_empty());
    let pending = agent
        .chat(&id, &json!({"text":"帮我检查当前服务器","mode":"assist"}))
        .unwrap();
    requests.recv().unwrap();
    assert_eq!(pending["mode"], "operate");
    let token = pending["pending"]["token"].as_str().unwrap();
    assert!(fixture.stats()["commands"].as_array().unwrap().is_empty());
    assert!(
        agent
            .chat(&id, &json!({"text":"同意执行","mode":"assist"}))
            .is_err(),
        "chat approval must not bypass the command card"
    );
    let denied = agent.resolve(&id, token, false).unwrap();
    assert_eq!(denied["result"]["denied"], true);
    assert!(fixture.stats()["commands"].as_array().unwrap().is_empty());
    let pending = agent
        .chat(&id, &json!({"text":"再次检查","mode":"assist"}))
        .unwrap();
    requests.recv().unwrap();
    let token = pending["pending"]["token"].as_str().unwrap();
    assert_eq!(pending["pending"]["command"], "echo agent-check");
    let resolved = agent.resolve(&id, token, true).unwrap();
    assert_eq!(resolved["mode"], "operate");
    assert_eq!(resolved["result"]["stdout"], "agent-check\r\n");
    let continuation = requests.recv().unwrap();
    assert!(continuation["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("帮我批准"));
    assert_eq!(
        continuation["messages"].as_array().unwrap().last().unwrap()["role"],
        "tool"
    );
    assert!(agent.resolve(&id, token, true).is_err());
    assert_eq!(fixture.stats()["commands"], json!(["echo agent-check"]));
    // Explicit chat still suppresses tools, including after an automatic operation.
    let chat = agent
        .chat(&id, &json!({"text":"解释刚才的结果","mode":"chat"}))
        .unwrap();
    assert_eq!(chat["mode"], "chat");
    assert!(requests.recv().unwrap().get("tools").is_none());
    thread.join().unwrap();
}

#[test]
#[ignore = "requires npm ci and local SSH/model fixtures"]
fn agent_chat_approval_isolation_and_execution_results() {
    let mut fixture = Fixture::start();
    let (directory, store, ssh, events, _) = service(true);
    let ssh = Arc::new(ssh);
    let id = ssh
        .connect(
            &fixture.profile(),
            "test-secret".into(),
            TerminalSize::default(),
        )
        .unwrap();
    wait(&events, |event| event["type"] == "connected");
    let tool = json!({"choices":[{"message":{"role":"assistant","content":"先查看诊断结果。","tool_calls":[{"id":"call-test","type":"function","function":{"name":"ssh_exec","arguments":"{\"command\":\"echo agent-check\",\"reason\":\"检查远端命令输出\"}"}}]}}]});
    let answer = json!({"choices":[{"message":{"role":"assistant","content":"已分析命令结果。"}}]});
    let (url, requests, thread) = model_fixture(vec![
        answer.clone(),
        tool.clone(),
        tool.clone(),
        tool,
        answer,
    ]);
    let agent = AgentService::new(store, ssh.clone()).unwrap();
    agent
        .configure(
            &json!({"baseUrl":url,"model":"test-model","apiKey":"fake-model-key","remember":false}),
        )
        .unwrap();
    assert_eq!(agent.settings()["hasKey"], true);
    assert!(!fs::read_to_string(directory.path().join("config.json"))
        .unwrap()
        .contains("fake-model-key"));
    let chat = agent
        .chat(
            "home",
            &json!({"text":"解释这个错误","mode":"chat","context":"manual-context"}),
        )
        .unwrap();
    assert!(chat["pending"].is_null());
    let request = requests.recv().unwrap();
    assert!(request.get("tools").is_none());
    assert!(request.to_string().contains("manual-context"));
    assert!(!request.to_string().contains("test-secret"));

    let first = agent
        .chat(&id, &json!({"text":"帮我检查服务器","mode":"approve"}))
        .unwrap();
    let request = requests.recv().unwrap();
    assert_eq!(request["tools"][0]["function"]["name"], "ssh_exec");
    assert!(request["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("不要先在聊天中询问是否执行"));
    assert!(!request.to_string().contains("manual-context"));
    assert!(fixture.stats()["commands"].as_array().unwrap().is_empty());
    assert!(
        events
            .try_iter()
            .all(|event| !event["type"].as_str().unwrap_or("").starts_with("agent-")),
        "proposing a command must not emit execution output"
    );
    let token = first["pending"]["token"].as_str().unwrap();
    assert!(agent.resolve(&id, "wrong-token", true).is_err());
    agent.resolve(&id, token, false).unwrap();
    assert!(agent.resolve(&id, token, true).is_err());
    let second = agent
        .chat(&id, &json!({"text":"再检查一次","mode":"approve"}))
        .unwrap();
    requests.recv().unwrap();
    agent.stop(&id);
    agent
        .resolve(&id, second["pending"]["token"].as_str().unwrap(), true)
        .unwrap();
    assert!(fixture.stats()["commands"].as_array().unwrap().is_empty());

    assert!(
        events
            .try_iter()
            .all(|event| !event["type"].as_str().unwrap_or("").starts_with("agent-")),
        "refused and stopped-before-start commands never reach the terminal"
    );

    let third = agent
        .chat(&id, &json!({"text":"确认诊断","mode":"approve"}))
        .unwrap();
    requests.recv().unwrap();
    let token = third["pending"]["token"].as_str().unwrap();
    let other = ssh
        .connect(
            &fixture.profile(),
            "test-secret".into(),
            TerminalSize::default(),
        )
        .unwrap();
    wait(&events, |event| {
        event["id"] == other && event["type"] == "connected"
    });
    assert!(agent.resolve(&other, token, true).is_err());
    assert!(third["pending"]["target"]
        .as_str()
        .unwrap()
        .starts_with("test@127.0.0.1:"));
    assert_eq!(third["pending"]["command"], "echo agent-check");
    let resolved = agent.resolve(&id, token, true).unwrap();
    assert_eq!(resolved["result"]["exitCode"], Value::Null);
    assert_eq!(resolved["result"]["sharedTerminal"], true);
    assert_eq!(resolved["result"]["stdout"], "agent-check\r\n");
    assert!(resolved["result"]["note"]
        .as_str()
        .unwrap()
        .contains("共享 PTY"));
    let request = requests.recv().unwrap();
    assert_eq!(
        request["messages"].as_array().unwrap().last().unwrap()["role"],
        "tool"
    );
    assert!(request.to_string().contains("agent-check"));
    assert_eq!(resolved["text"], "已分析命令结果。");
    assert!(agent.resolve(&id, token, true).is_err());
    assert_eq!(fixture.stats()["commands"], json!(["echo agent-check"]));
    thread.join().unwrap();

    let result = ssh
        .exec(&id, "__agent_stderr", Arc::new(AtomicBool::new(false)))
        .unwrap();
    assert_eq!(result["exitCode"], 7);
    assert_eq!(result["stderr"], "test failure\n");
    let result = ssh
        .exec(&id, "__agent_large", Arc::new(AtomicBool::new(false)))
        .unwrap();
    assert_eq!(result["truncated"], true);
    assert!(result["stdout"].as_str().unwrap().len() <= 48_000);
    let cancelled = Arc::new(AtomicBool::new(false));
    let worker_ssh = ssh.clone();
    let worker_id = id.clone();
    let worker_cancelled = cancelled.clone();
    let worker =
        std::thread::spawn(move || worker_ssh.exec(&worker_id, "__agent_wait", worker_cancelled));
    std::thread::sleep(Duration::from_millis(100));
    ssh.input(&id, "echo terminal-still-works\r").unwrap();
    wait_text(&events, "terminal-still-works");
    cancelled.store(true, Ordering::SeqCst);
    assert_eq!(worker.join().unwrap().unwrap()["cancelled"], true);
    ssh.destroy();
}

#[test]
#[ignore = "requires npm ci and a local Node.js SSH fixture"]
fn agent_terminal_streams_before_completion_and_reports_failures() {
    let fixture = Fixture::start();
    let (_directory, _store, ssh, events, _) = service(true);
    let ssh = Arc::new(ssh);
    let id = ssh
        .connect(
            &fixture.profile(),
            "test-secret".into(),
            TerminalSize::default(),
        )
        .unwrap();
    wait(&events, |event| event["type"] == "connected");
    let cancelled = Arc::new(AtomicBool::new(false));
    let worker_ssh = ssh.clone();
    let worker_id = id.clone();
    let worker_cancelled = cancelled.clone();
    let worker =
        std::thread::spawn(move || worker_ssh.exec(&worker_id, "__agent_stream", worker_cancelled));
    let started = wait(&events, |event| event["type"] == "agent-start");
    assert_eq!(started["id"], id);
    assert_eq!(started["command"], "__agent_stream");
    let mut stdout = String::new();
    let mut stderr = String::new();
    while stdout != "你好，实时输出\n" || stderr != "实时错误\n" {
        let event = events.recv_timeout(Duration::from_secs(5)).unwrap();
        if event["type"] == "agent-data" {
            assert_eq!(event["execution"], started["execution"]);
            assert_eq!(event["id"], id);
            let output = if event["stream"] == "stdout" {
                &mut stdout
            } else {
                &mut stderr
            };
            output.push_str(event["data"].as_str().unwrap());
        } else {
            assert_ne!(
                event["type"], "agent-end",
                "output must arrive before completion"
            );
        }
    }
    assert!(
        !worker.is_finished(),
        "live output cannot wait for the exec reply"
    );
    ssh.input(&id, "echo terminal-while-agent-streams\r")
        .unwrap();
    wait_text(&events, "terminal-while-agent-streams");
    cancelled.store(true, Ordering::SeqCst);
    let result = worker.join().unwrap().unwrap();
    assert_eq!(result["stdout"], stdout);
    assert_eq!(result["stderr"], stderr);
    let ended = wait(&events, |event| event["type"] == "agent-end");
    assert_eq!(ended["execution"], started["execution"]);
    assert_eq!(ended["result"]["cancelled"], true);
    assert!(
        ended["result"]["stdout"].is_null(),
        "completion does not replay streamed output"
    );

    let result = ssh
        .exec(&id, "__agent_stderr", Arc::new(AtomicBool::new(false)))
        .unwrap();
    let mut output = String::new();
    let mut errors = String::new();
    loop {
        let event = events.recv_timeout(Duration::from_secs(5)).unwrap();
        if event["type"] == "agent-data" {
            if event["stream"] == "stdout" {
                output.push_str(event["data"].as_str().unwrap());
            } else {
                errors.push_str(event["data"].as_str().unwrap());
            }
        }
        if event["type"] == "agent-end" {
            assert_eq!(event["result"]["exitCode"], 7);
            break;
        }
    }
    assert_eq!(result["stdout"], output);
    assert_eq!(result["stderr"], errors);
    assert_eq!(errors, "test failure\n");

    let result = ssh
        .exec(&id, "__agent_large", Arc::new(AtomicBool::new(false)))
        .unwrap();
    let mut bytes = 0;
    loop {
        let event = events.recv_timeout(Duration::from_secs(5)).unwrap();
        if event["type"] == "agent-data" {
            bytes += event["data"].as_str().unwrap().len();
        }
        if event["type"] == "agent-end" {
            assert_eq!(event["result"]["truncated"], true);
            break;
        }
    }
    assert_eq!(bytes, result["stdout"].as_str().unwrap().len());
    assert!(
        bytes <= 48_000,
        "terminal streaming obeys the capture limit"
    );

    ssh.input(&id, "cd /tmp\r").unwrap();
    wait_text(&events, "test@mochi_ssh:~$");
    let result = ssh
        .exec_shell(&id, "pwd", Arc::new(AtomicBool::new(false)))
        .unwrap();
    assert_eq!(result["sharedTerminal"], true);
    assert_eq!(result["stdout"], "/tmp\r\n");
    assert!(result["exitCode"].is_null());
    wait(&events, |event| event["type"] == "agent-end");

    let worker_ssh = ssh.clone();
    let worker_id = id.clone();
    let worker = std::thread::spawn(move || {
        worker_ssh.exec(&worker_id, "__agent_wait", Arc::new(AtomicBool::new(false)))
    });
    wait(&events, |event| event["type"] == "agent-start");
    ssh.destroy();
    assert!(worker.join().unwrap().is_err());
    let ended = wait(&events, |event| event["type"] == "agent-end");
    assert!(
        ended["error"].is_string(),
        "disconnect must not look like a successful command"
    );
}

#[test]
#[ignore = "requires npm ci and a local Node.js SSH fixture"]
fn password_terminal_sftp_forward_and_cleanup() {
    let mut fixture = Fixture::start();
    let (_dir, _store, ssh, rx, _) = service(true);
    let id = ssh
        .connect(
            &fixture.profile(),
            "test-secret".into(),
            TerminalSize {
                cols: 101,
                rows: 31,
            },
        )
        .unwrap();
    wait(&rx, |e| e["type"] == "connected");
    wait_text(&rx, "你好，世界！");
    ssh.input(&id, "echo Rust终端\n").unwrap();
    wait_text(&rx, "Rust终端");
    ssh.resize(
        &id,
        TerminalSize {
            cols: 120,
            rows: 40,
        },
    )
    .unwrap();
    let listing = ssh.list(&id, "").unwrap();
    assert_eq!(listing["path"], "/home/test");
    assert_eq!(listing["entries"][0]["name"], "hello.txt");
    assert!(ssh.exists(&id, "/home/test/hello.txt").unwrap());
    assert!(!ssh.exists(&id, "/home/test/missing").unwrap());
    let files = tempfile::tempdir().unwrap();
    let upload = files.path().join("upload.bin");
    let download = files.path().join("download.bin");
    let bytes: Vec<u8> = (0..2_097_152).map(|n| (n % 251) as u8).collect();
    fs::write(&upload, &bytes).unwrap();
    std::thread::scope(|scope| {
        let task =
            scope.spawn(|| ssh.transfer(&id, true, upload, "/home/test/roundtrip.bin".into()));
        wait(&rx, |e| e["type"] == "transfer");
        ssh.input(&id, "echo concurrent-terminal\n").unwrap();
        wait_text(&rx, "concurrent-terminal");
        task.join().unwrap().unwrap();
    });
    ssh.transfer(
        &id,
        false,
        download.clone(),
        "/home/test/roundtrip.bin".into(),
    )
    .unwrap();
    assert_eq!(fs::read(&download).unwrap(), bytes);
    fs::write(&download, b"existing").unwrap();
    assert!(ssh
        .transfer(&id, false, download.clone(), "/missing".into())
        .is_err());
    assert_eq!(fs::read(&download).unwrap(), b"existing");
    let ephemeral = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = ephemeral.local_addr().unwrap().port();
    drop(ephemeral);
    let local_forward = || {
        ForwardRequest::validate(&json!({
            "kind": "local",
            "localPort": port,
            "remoteHost": "127.0.0.1",
            "remotePort": 80
        }))
        .unwrap()
    };
    ssh.forward(&id, local_forward()).unwrap();
    assert!(ssh.forward(&id, local_forward()).is_err());
    let mut socket = TcpStream::connect(("127.0.0.1", port)).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    socket.write_all(b"hello").unwrap();
    let mut response = [0; 13];
    socket.read_exact(&mut response).unwrap();
    assert_eq!(&response, b"tunnel: hello");
    socket.shutdown(Shutdown::Write).unwrap();
    drop(socket);
    std::thread::scope(|scope| {
        let mut clients = Vec::new();
        for _ in 0..6 {
            clients.push(scope.spawn(move || {
                let mut socket = TcpStream::connect(("127.0.0.1", port)).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                socket.write_all(b"parallel").unwrap();
                let mut reply = [0; 16];
                socket.read_exact(&mut reply).unwrap();
                assert_eq!(&reply, b"tunnel: parallel");
            }));
        }
        assert_eq!(ssh.list(&id, "").unwrap()["path"], "/home/test");
        for client in clients {
            client.join().unwrap();
        }
    });
    ssh.stop_forward(&id, "local", port).unwrap();
    assert!(TcpStream::connect(("127.0.0.1", port)).is_err());
    let stats = fixture.stats();
    assert!(stats["windows"]
        .as_array()
        .unwrap()
        .iter()
        .any(|w| w["cols"] == 120 && w["rows"] == 40));
    ssh.disconnect(&id);
    wait(&rx, |e| e["type"] == "closed");
    assert_eq!(ssh.active_count(), 0);
}

#[test]
#[ignore = "requires npm ci and a local Node.js SSH fixture"]
fn private_key_and_keyboard_authentication() {
    let mut fixture = Fixture::start();
    let (_dir, _store, ssh, rx, interaction) = service(true);
    let mut profile = fixture.profile();
    profile["auth"] = json!("key");
    profile["keyPath"] = fixture.info["keyPath"].clone();
    let id = ssh
        .connect(&profile, String::new(), TerminalSize::default())
        .unwrap();
    wait(&rx, |e| e["type"] == "connected");
    ssh.disconnect(&id);
    wait(&rx, |e| e["type"] == "closed");
    let id = ssh
        .connect(
            &fixture.profile(),
            "wrong-password".into(),
            TerminalSize::default(),
        )
        .unwrap();
    wait(&rx, |e| e["type"] == "connected");
    assert_eq!(interaction.prompts.load(Ordering::Relaxed), 1);
    ssh.disconnect(&id);
    wait(&rx, |e| e["type"] == "closed");
    let stats = fixture.stats();
    assert!(stats["authentications"]
        .as_array()
        .unwrap()
        .contains(&json!("publickey")));
    assert!(stats["authentications"]
        .as_array()
        .unwrap()
        .contains(&json!("keyboard-interactive")));
}

#[test]
#[ignore = "requires npm ci and a local Node.js SSH fixture"]
fn refuses_untrusted_and_changed_host_keys_before_authentication() {
    let mut fixture = Fixture::start();
    for trust in [false, true] {
        let (_dir, store, ssh, rx, _) = service(trust);
        if trust {
            store
                .lock()
                .unwrap()
                .trust_host(
                    &format!("127.0.0.1:{}", fixture.info["port"]),
                    "SHA256:wrong",
                )
                .unwrap();
        }
        ssh.connect(
            &fixture.profile(),
            "test-secret".into(),
            TerminalSize::default(),
        )
        .unwrap();
        let error = wait(&rx, |e| e["type"] == "error");
        assert!(error["message"].as_str().unwrap().contains(if trust {
            "指纹发生变化"
        } else {
            "未信任"
        }));
        wait(&rx, |e| e["type"] == "closed");
    }
    assert!(fixture.stats()["authentications"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[test]
#[ignore = "requires npm ci and a local Node.js SSH fixture"]
fn cancellation_closes_connecting_sessions() {
    let fixture = Fixture::start();
    let (_dir, _store, ssh, rx, _) = service(true);
    let id = ssh
        .connect(
            &fixture.profile(),
            "test-secret".into(),
            TerminalSize::default(),
        )
        .unwrap();
    ssh.disconnect(&id);
    wait(&rx, |e| e["type"] == "closed");
    assert_eq!(ssh.active_count(), 0);
}

#[test]
#[ignore = "requires npm ci and a local Node.js SSH fixture"]
fn ed25519_host_and_openssh_private_key() {
    let fixture = Fixture::with_key_type(true);
    let (_dir, _store, ssh, rx, _) = service(true);
    let mut profile = fixture.profile();
    profile["auth"] = json!("key");
    profile["keyPath"] = fixture.info["keyPath"].clone();
    let id = ssh
        .connect(&profile, String::new(), TerminalSize::default())
        .unwrap();
    wait(&rx, |e| e["type"] == "connected");
    ssh.input(&id, "echo ed25519-ok\n").unwrap();
    wait_text(&rx, "ed25519-ok");
    ssh.disconnect(&id);
    wait(&rx, |e| e["type"] == "closed");
}

#[test]
#[ignore = "requires npm ci and a local Node.js SSH fixture"]
fn jump_host_chain_connects_through_bastion() {
    let bastion = Fixture::with_args(&["--direct-tcpip"]);
    let target = Fixture::with_key_type(false);
    let (_dir, store, ssh, rx, _) = service(true);
    store
        .lock()
        .unwrap()
        .put_profile(&json!({
            "id": "bastion", "name": "bastion", "host": "127.0.0.1",
            "port": bastion.info["port"], "username": "test", "auth": "password",
            "remember": true, "secret": "test-secret"
        }))
        .unwrap();
    let mut profile = target.profile();
    profile["id"] = json!("target");
    profile["remember"] = json!(true);
    profile["jump"] = json!(["bastion"]);
    let id = ssh
        .connect(&profile, "test-secret".into(), TerminalSize::default())
        .unwrap();
    wait(&rx, |event| event["type"] == "connected");
    wait_text(&rx, "Welcome to Mochi_SSH test server");
    ssh.disconnect(&id);
    wait(&rx, |event| event["type"] == "closed");
    assert_eq!(ssh.active_count(), 0);
}

#[test]
#[ignore = "requires npm ci and a local Node.js SSH fixture"]
fn dynamic_socks_and_remote_forwarding() {
    let fixture = Fixture::with_args(&["--forward-out"]);
    let (_dir, _store, ssh, rx, _) = service(true);
    let id = ssh
        .connect(&fixture.profile(), "test-secret".into(), TerminalSize::default())
        .unwrap();
    wait(&rx, |event| event["type"] == "connected");

    // 动态 SOCKS5 转发：连入本地端口，经 fixture 的 tcpip echo 转发。
    let probe = TcpListener::bind("127.0.0.1:0").unwrap();
    let socks_port = probe.local_addr().unwrap().port();
    drop(probe);
    ssh.forward(
        &id,
        mochi_ssh_core::ForwardRequest::validate(
            &json!({"kind":"dynamic","localPort":socks_port}),
        )
        .unwrap(),
    )
    .unwrap();
    let started = Instant::now();
    let mut socks = loop {
        match TcpStream::connect(("127.0.0.1", socks_port)) {
            Ok(stream) => break stream,
            Err(_) if started.elapsed() < Duration::from_secs(5) => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => panic!("socks listener not ready: {error}"),
        }
    };
    socks
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    socks.write_all(&[5, 1, 0]).unwrap();
    let mut greeting = [0u8; 2];
    socks.read_exact(&mut greeting).unwrap();
    assert_eq!(greeting, [5, 0]);
    socks.write_all(&[5, 1, 0, 3, 11]).unwrap();
    socks.write_all(b"example.com").unwrap();
    socks.write_all(&22u16.to_be_bytes()).unwrap();
    let mut reply = [0u8; 10];
    socks.read_exact(&mut reply).unwrap();
    assert_eq!(&reply[..2], &[5, 0]);
    socks.write_all(b"ping").unwrap();
    let mut echoed = [0u8; 11];
    socks.read_exact(&mut echoed).unwrap();
    assert_eq!(&echoed, b"tunnel: ping");
    ssh.stop_forward(&id, "dynamic", socks_port).unwrap();

    // 远程转发：服务器送回 forwarded-tcpip 通道，接到本机 echo 服务。
    let echo = TcpListener::bind("127.0.0.1:0").unwrap();
    let echo_port = echo.local_addr().unwrap().port();
    let (tx, done) = crossbeam_channel::bounded::<String>(1);
    std::thread::spawn(move || {
        if let Ok((mut socket, _)) = echo.accept() {
            let _ = socket.set_read_timeout(Some(Duration::from_secs(10)));
            let _ = socket.write_all(b"local-hello\n");
            let mut buffer = [0u8; 256];
            let mut received = String::new();
            while received.len() < 4096 {
                match socket.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        received.push_str(&String::from_utf8_lossy(&buffer[..n]));
                        if received.contains("remote: local-hello") {
                            break;
                        }
                    }
                }
            }
            let _ = tx.send(received);
            std::thread::sleep(Duration::from_millis(150));
        }
    });
    let remote_port = 45678u16;
    ssh.forward(
        &id,
        mochi_ssh_core::ForwardRequest::validate(&json!({
            "kind":"remote","localPort":echo_port,"remotePort":remote_port,"bindHost":"127.0.0.1"
        }))
        .unwrap(),
    )
    .unwrap();
    let received = done
        .recv_timeout(Duration::from_secs(10))
        .expect("remote forward did not reach local service");
    assert!(
        received.contains("remote: local-hello"),
        "unexpected data: {received:?}"
    );
    ssh.stop_forward(&id, "remote", remote_port).unwrap();
    ssh.disconnect(&id);
    wait(&rx, |event| event["type"] == "closed");
    assert_eq!(ssh.active_count(), 0);
}

#[test]
#[ignore = "requires npm ci and a local Node.js SSH fixture"]
fn remote_file_edit_detects_conflicts_and_saves() {
    let fixture = Fixture::start();
    let (_dir, _store, ssh, rx, _) = service(true);
    let id = ssh
        .connect(&fixture.profile(), "test-secret".into(), TerminalSize::default())
        .unwrap();
    wait(&rx, |event| event["type"] == "connected");
    let path = "/home/test/hello.txt";
    let file = ssh.read_file(&id, path).unwrap();
    let content = file["content"].as_str().unwrap().to_string();
    assert!(content.contains("Hello from SFTP"));
    let mtime = file["mtime"].as_u64().unwrap();
    let size = file["size"].as_u64().unwrap();
    assert!(ssh
        .write_file(&id, path, "changed", mtime + 1, size, false)
        .is_err());
    let saved = ssh
        .write_file(&id, path, "new content\n", mtime, size, false)
        .unwrap();
    assert_eq!(saved["size"], 12);
    let reread = ssh.read_file(&id, path).unwrap();
    assert_eq!(reread["content"], "new content\n");
    ssh.mkdir(&id, "/home/test/newdir").unwrap();
    ssh.mkdir(&id, "/home/test/newdir").unwrap();
    assert!(ssh.exists(&id, "/home/test/newdir").unwrap());
    ssh.disconnect(&id);
    wait(&rx, |event| event["type"] == "closed");
}

struct MemoryCredentials(Mutex<HashMap<String, String>>);
impl Credentials for MemoryCredentials {
    fn available(&self) -> bool {
        true
    }
    fn get(&self, id: &str) -> anyhow::Result<Option<String>> {
        Ok(self.0.lock().unwrap().get(id).cloned())
    }
    fn set(&self, id: &str, secret: &str) -> anyhow::Result<()> {
        self.0.lock().unwrap().insert(id.into(), secret.into());
        Ok(())
    }
    fn delete(&self, id: &str) -> anyhow::Result<()> {
        self.0.lock().unwrap().remove(id);
        Ok(())
    }
}

#[test]
#[ignore = "requires npm ci and a local Node.js SSH fixture"]
fn mcp_stdio_tools_cover_connect_exec_sftp_and_permissions() {
    let fixture = Fixture::start();
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::with_credentials(
        dir.path(),
        Arc::new(MemoryCredentials(Mutex::new(HashMap::new()))),
    )
    .unwrap();
    store
        .put_profile(&json!({
            "id": "fixture", "name": "fixture", "host": "127.0.0.1", "port": fixture.info["port"],
            "username": "test", "auth": "password", "remember": true, "secret": "test-secret"
        }))
        .unwrap();
    let store = Arc::new(Mutex::new(store));
    let mut server = McpServer::new(store.clone());
    let call = |server: &mut McpServer, method: &str, params: Value| -> Value {
        let line =
            json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string();
        let response = server.handle_line(&line).expect("expected a response");
        serde_json::from_str(&response).unwrap()
    };
    let tool = |server: &mut McpServer, name: &str, arguments: Value| -> Value {
        call(
            server,
            "tools/call",
            json!({"name": name, "arguments": arguments}),
        )
    };
    let init = call(
        &mut server,
        "initialize",
        json!({"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}}),
    );
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    let listed = tool(&mut server, "list_connections", json!({}));
    let listed_text = listed["result"]["content"][0]["text"].as_str().unwrap();
    assert!(listed_text.contains("\"fixture\""), "{listed_text}");
    assert!(!listed_text.contains("test-secret"));
    let connected = tool(&mut server, "connect", json!({"connection": "fixture"}));
    assert_eq!(
        connected["result"]["isError"], false,
        "connect failed: {connected}"
    );
    let connected_value: Value =
        serde_json::from_str(connected["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let session_id = connected_value["session_id"].as_str().unwrap().to_string();

    let readonly = tool(
        &mut server,
        "exec",
        json!({"session_id": session_id, "command": "uptime"}),
    );
    assert_eq!(readonly["result"]["isError"], false, "{readonly}");
    let readonly_value: Value =
        serde_json::from_str(readonly["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(readonly_value["stdout"], "ok: uptime\n");
    assert_eq!(readonly_value["approval"], "read-only-auto");

    // 默认关闭写入：非只读命令与写入工具被拒绝。
    let denied = tool(
        &mut server,
        "exec",
        json!({"session_id": session_id, "command": "rm /tmp/mochi-test"}),
    );
    assert_eq!(denied["result"]["isError"], true, "{denied}");
    assert!(denied["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("权限策略"));
    let write_denied = tool(
        &mut server,
        "sftp_write",
        json!({"session_id": session_id, "path": "/home/test/new.txt", "content": "hi"}),
    );
    assert_eq!(write_denied["result"]["isError"], true);
    let forward_denied = tool(
        &mut server,
        "forward_start",
        json!({"session_id": session_id, "kind": "dynamic", "local_port": 1080}),
    );
    assert_eq!(forward_denied["result"]["isError"], true);

    // 开启写入后：执行、写文件、覆盖校验。
    store
        .lock()
        .unwrap()
        .save_settings(mochi_ssh_core::Settings::validate(&json!({"mcpAllowWrite": true})))
        .unwrap();
    let allowed = tool(
        &mut server,
        "exec",
        json!({"session_id": session_id, "command": "rm /tmp/mochi-test"}),
    );
    assert_eq!(allowed["result"]["isError"], false, "{allowed}");
    let allowed_value: Value =
        serde_json::from_str(allowed["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(allowed_value["approval"], "write-enabled");
    assert_eq!(allowed_value["stdout"], "ok: rm /tmp/mochi-test\n");
    let written = tool(
        &mut server,
        "sftp_write",
        json!({"session_id": session_id, "path": "/home/test/new.txt", "content": "hello mcp"}),
    );
    assert_eq!(written["result"]["isError"], false, "{written}");
    let exists_denied = tool(
        &mut server,
        "sftp_write",
        json!({"session_id": session_id, "path": "/home/test/new.txt", "content": "again"}),
    );
    assert_eq!(exists_denied["result"]["isError"], true);
    assert!(exists_denied["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("overwrite"));
    let overwritten = tool(
        &mut server,
        "sftp_write",
        json!({"session_id": session_id, "path": "/home/test/new.txt", "content": "again", "overwrite": true}),
    );
    assert_eq!(overwritten["result"]["isError"], false, "{overwritten}");
    let read_new = tool(
        &mut server,
        "sftp_read",
        json!({"session_id": session_id, "path": "/home/test/new.txt"}),
    );
    assert_eq!(read_new["result"]["isError"], false);
    assert!(read_new["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("again"));

    let files = tool(
        &mut server,
        "sftp_list",
        json!({"session_id": session_id, "path": "/home/test"}),
    );
    assert!(files["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("hello.txt"));
    let read = tool(
        &mut server,
        "sftp_read",
        json!({"session_id": session_id, "path": "/home/test/hello.txt"}),
    );
    assert!(read["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("Hello from SFTP"));

    std::thread::sleep(Duration::from_millis(150));
    let terminal = tool(
        &mut server,
        "read_terminal",
        json!({"session_id": session_id}),
    );
    assert!(terminal["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("Welcome"));

    let monitor = tool(
        &mut server,
        "monitor",
        json!({"session_id": session_id}),
    );
    assert_eq!(monitor["result"]["isError"], false, "{monitor}");
    assert!(monitor["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("\"supported\": false"));

    let sessions = tool(&mut server, "list_sessions", json!({}));
    assert!(sessions["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains(&session_id));
    let disconnected = tool(
        &mut server,
        "disconnect",
        json!({"session_id": session_id}),
    );
    assert_eq!(disconnected["result"]["isError"], false, "{disconnected}");
    let after = tool(
        &mut server,
        "exec",
        json!({"session_id": session_id, "command": "uptime"}),
    );
    assert_eq!(after["result"]["isError"], true);
}
