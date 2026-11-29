//! release binary の smoke test。
//!
//! - `SUBAGENT_RELEASE_BIN_DIR` が無ければ、この build の bin（`CARGO_BIN_EXE_*`）を確かめる
//!   （普段の `cargo test` でも走る）。
//! - `SUBAGENT_RELEASE_BIN_DIR` があれば、そこにある release asset
//!   `hermes-subagent-<agent>[.exe]` を確かめる。4 つとも無ければ失敗する（release.yml の verify）。
//! - 期待する version は `SUBAGENT_RELEASE_EXPECT_VERSION`（release.yml は Cargo.toml の version を渡す。tag push の時は `check` job で tag と一致することを確かめ済み）、無ければ
//!   `CARGO_PKG_VERSION`。
//!
//! 子プロセスには API 鍵・`SUBAGENT_*` / `ANTHROPIC_*` などの env を渡さない（鍵が要る確認だけ
//! ダミーの鍵を渡す）。proxy は test が bind した 127.0.0.1 の port に向ける。
//! 起動・initialize・tools/list では proxy に接続が来ないことを、typed tool の呼び出しでは
//! Claude API への接続が proxy に `CONNECT` で来る（HTTP client が proxy の env に従う）ことを
//! 確かめる。proxy は 403 を返して何も中継しないので、外へは通信しない。読み出しはすべて timeout 付き。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// 応答・終了を待つ上限
const TIMEOUT: Duration = Duration::from_secs(30);

/// ダミーの API 鍵（本物ではない）
const DUMMY_KEY: &str = "sk-test-dummy";

/// proxy の env（全部 test の listener に向ける）
const PROXY_ENV: &[&str] = &[
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
];

struct Bin {
    /// typed tool の名前（`research` など）
    agent: &'static str,
    /// Cargo の bin 名（`--version` が出す名前）
    cargo_name: &'static str,
    /// initialize の serverInfo.name
    server_name: &'static str,
    path: PathBuf,
}

/// (agent, Cargo の bin 名, serverInfo.name, この build の bin)
const AGENTS: [(&str, &str, &str, &str); 4] = [
    (
        "research",
        "research-server",
        "ResearchAgent",
        env!("CARGO_BIN_EXE_research-server"),
    ),
    (
        "codegen",
        "codegen-server",
        "CodeGenAgent",
        env!("CARGO_BIN_EXE_codegen-server"),
    ),
    (
        "review",
        "review-server",
        "ReviewAgent",
        env!("CARGO_BIN_EXE_review-server"),
    ),
    (
        "document",
        "document-server",
        "DocumentAgent",
        env!("CARGO_BIN_EXE_document-server"),
    ),
];

fn release_dir() -> Option<PathBuf> {
    std::env::var_os("SUBAGENT_RELEASE_BIN_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn bins() -> Vec<Bin> {
    let dir = release_dir();
    let bins: Vec<Bin> = AGENTS
        .iter()
        .map(|&(agent, cargo_name, server_name, exe)| Bin {
            agent,
            cargo_name,
            server_name,
            path: match &dir {
                Some(d) => d.join(format!(
                    "hermes-subagent-{agent}{}",
                    std::env::consts::EXE_SUFFIX
                )),
                None => PathBuf::from(exe),
            },
        })
        .collect();
    let missing: Vec<String> = bins
        .iter()
        .filter(|b| !b.path.is_file())
        .map(|b| b.path.display().to_string())
        .collect();
    assert!(missing.is_empty(), "release binaries missing: {missing:?}");
    bins
}

fn expected_version() -> String {
    std::env::var("SUBAGENT_RELEASE_EXPECT_VERSION")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string())
}

/// 鍵・backend・mode などを外し、proxy を `proxy` に向けた Command
fn command(bin: &Bin, cwd: &std::path::Path, proxy: &str) -> Command {
    let mut cmd = Command::new(&bin.path);
    cmd.current_dir(cwd);
    for (k, _) in std::env::vars_os() {
        let k = k.to_string_lossy();
        if k.starts_with("SUBAGENT_")
            || k.starts_with("ANTHROPIC_")
            || k.eq_ignore_ascii_case("no_proxy")
            || k == "AGENT_ID"
            || k == "MAX_CONCURRENT"
            || k == "NOTION_TOKEN"
        {
            cmd.env_remove(k.as_ref());
        }
    }
    for k in PROXY_ENV {
        cmd.env(k, proxy);
    }
    cmd.env("SUBAGENT_ROOTS", std::path::absolute(cwd).unwrap());
    cmd
}

/// 外への接続を捕まえる listener（接続が来たら失敗にする）
struct Trap {
    listener: TcpListener,
    uri: String,
}

impl Trap {
    fn new() -> Trap {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let uri = format!("http://{}", listener.local_addr().unwrap());
        Trap { listener, uri }
    }

    fn assert_untouched(&self, who: &str) {
        match self.listener.accept() {
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Ok((_, peer)) => panic!("{who}: connected to the proxy trap from {peer}"),
            Err(e) => panic!("{who}: accept on the proxy trap failed: {e}"),
        }
    }
}

/// proxy として接続を受け、request の最初の行（`CONNECT host:port HTTP/1.1` など）を記録して
/// 403 を返す listener。外へは何も中継しない
struct ConnectTrap {
    uri: String,
    lines: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ConnectTrap {
    fn new() -> ConnectTrap {
        use std::sync::atomic::Ordering;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let uri = format!("http://{}", listener.local_addr().unwrap());
        let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (l, st) = (lines.clone(), stop.clone());
        let thread = std::thread::spawn(move || {
            while !st.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut conn, _)) => {
                        let _ = conn.set_nonblocking(false);
                        let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
                        let mut head = Vec::new();
                        let mut buf = [0u8; 1024];
                        while !head.windows(4).any(|w| w == b"\r\n\r\n") && head.len() < 8192 {
                            match conn.read(&mut buf) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => head.extend_from_slice(&buf[..n]),
                            }
                        }
                        let text = String::from_utf8_lossy(&head);
                        l.lock()
                            .unwrap()
                            .push(text.lines().next().unwrap_or_default().to_string());
                        let _ = conn.write_all(
                            b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => break,
                }
            }
        });
        ConnectTrap {
            uri,
            lines,
            stop,
            thread: Some(thread),
        }
    }

    fn lines(&self) -> Vec<String> {
        self.lines.lock().unwrap().clone()
    }
}

impl Drop for ConnectTrap {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// 終了を `TIMEOUT` まで待つ。過ぎたら kill して失敗にする
fn wait_exit(child: &mut Child, who: &str) -> ExitStatus {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if start.elapsed() > TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{who}: did not exit within {TIMEOUT:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// 引数を渡して起動し、stdin を開いたまま終了を待つ（server を起動していれば終わらない）
fn run_args(bin: &Bin, args: &[&str]) -> (ExitStatus, String, String) {
    let dir = tempfile::tempdir().unwrap();
    let trap = Trap::new();
    let mut child = command(bin, dir.path(), &trap.uri)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn");
    let stdin = child.stdin.take();
    let mut out = child.stdout.take().unwrap();
    let mut err = child.stderr.take().unwrap();
    let out_t = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        s
    });
    let err_t = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = err.read_to_string(&mut s);
        s
    });
    let status = wait_exit(&mut child, bin.agent);
    drop(stdin);
    trap.assert_untouched(bin.agent);
    (status, out_t.join().unwrap(), err_t.join().unwrap())
}

struct Session {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<String>,
    next_id: u64,
    agent: &'static str,
}

impl Session {
    fn spawn(bin: &Bin, cwd: &std::path::Path, proxy: &str, envs: &[(&str, &str)]) -> Session {
        let mut child = command(bin, cwd, proxy)
            .envs(envs.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn");
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        // 別 thread で読み、受け取る側は recv_timeout で待つ（server が詰まっても test を止めない）
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Session {
            child,
            stdin,
            rx,
            next_id: 0,
            agent: bin.agent,
        }
    }

    fn send(&mut self, msg: Value) {
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = self
                .rx
                .recv_timeout(left)
                .unwrap_or_else(|e| panic!("{}: no response to {method}: {e}", self.agent));
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let msg: Value = serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("{}: non-JSON stdout line {line:?}: {e}", self.agent));
            if msg.get("id") == Some(&json!(id)) {
                assert!(
                    msg.get("error").is_none(),
                    "{}: {method}: {msg}",
                    self.agent
                );
                return msg["result"].clone();
            }
        }
    }

    fn initialize(&mut self) -> Value {
        let r = self.request(
            "initialize",
            json!({ "protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": { "name": "smoke", "version": "0" } }),
        );
        self.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        r
    }

    /// stdin を閉じて終了を待つ
    fn close(mut self) -> ExitStatus {
        drop(self.stdin.take());
        wait_exit(&mut self.child, self.agent)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn initialize_and_hermes_tools_list_with_a_dummy_key_and_no_network() {
    let version = expected_version();
    for bin in bins() {
        let dir = tempfile::tempdir().unwrap();
        let trap = Trap::new();
        let mut s = Session::spawn(
            &bin,
            dir.path(),
            &trap.uri,
            &[("SUBAGENT_ANTHROPIC_API_KEY", DUMMY_KEY)],
        );
        let init = s.initialize();
        assert_eq!(
            init["serverInfo"]["name"], bin.server_name,
            "{}: serverInfo.name",
            bin.agent
        );
        assert_eq!(
            init["serverInfo"]["version"], version,
            "{}: serverInfo.version",
            bin.agent
        );
        // 既定（hermes）は typed tool 1 つだけ
        let list = s.request("tools/list", json!({}));
        let names: Vec<&str> = list["tools"]
            .as_array()
            .unwrap_or_else(|| panic!("{}: tools/list: {list}", bin.agent))
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, [bin.agent], "{}: hermes tools/list", bin.agent);
        let status = s.close();
        assert!(
            status.success(),
            "{}: exit after stdin close: {status}",
            bin.agent
        );
        trap.assert_untouched(bin.agent);
    }
}

/// typed tool の最小の引数
fn typed_args(agent: &str) -> Value {
    match agent {
        "research" => json!({ "query": "rust" }),
        "codegen" => json!({ "task": "add two numbers" }),
        "review" => json!({ "code": "fn main() {}" }),
        "document" => json!({ "content": "# T" }),
        _ => unreachable!(),
    }
}

#[test]
fn typed_call_with_a_dummy_key_goes_only_to_the_proxy_trap() {
    for bin in bins() {
        let dir = tempfile::tempdir().unwrap();
        let trap = ConnectTrap::new();
        let mut s = Session::spawn(
            &bin,
            dir.path(),
            &trap.uri,
            &[
                ("SUBAGENT_ANTHROPIC_API_KEY", DUMMY_KEY),
                // 応答を TIMEOUT より前に返させる
                ("SUBAGENT_DEADLINE_SECS", "20"),
            ],
        );
        s.initialize();
        let r = s.request(
            "tools/call",
            json!({ "name": bin.agent, "arguments": typed_args(bin.agent) }),
        );
        assert_eq!(r["isError"], true, "{}: tools/call: {r}", bin.agent);
        // HTTP client は proxy の env に従い、Claude API への接続を trap に CONNECT で頼んだ
        // （trap は 403 を返すので、外へは届かない）
        let lines = trap.lines();
        assert!(
            !lines.is_empty() && lines.iter().all(|l| l.starts_with("CONNECT ")),
            "{}: proxy trap saw {lines:?}",
            bin.agent
        );
        assert!(
            lines.iter().any(|l| l.contains(":443 ")),
            "{}: proxy trap saw {lines:?}",
            bin.agent
        );
        drop(s);
    }
}

#[test]
fn closing_stdin_before_initialize_exits() {
    for bin in bins() {
        let dir = tempfile::tempdir().unwrap();
        let trap = Trap::new();
        let s = Session::spawn(&bin, dir.path(), &trap.uri, &[]);
        // 終了するまで待つ（終了コードは問わない。終わらなければ wait_exit が失敗にする）
        s.close();
        trap.assert_untouched(bin.agent);
    }
}

/// feature `replay` 無しの build が `SUBAGENT_LLM_BACKEND=replay` を拒むときの文面（src/llm/settings.rs）
const REPLAY_REJECTED: &str =
    "SUBAGENT_LLM_BACKEND=replay is only available in a build with the `replay` feature";

#[test]
fn replay_backend_is_rejected_without_the_replay_feature() {
    // この build の bin は test と同じ feature で作られる。release asset は feature 無しで作る
    if release_dir().is_none() && cfg!(feature = "replay") {
        eprintln!("skip: bins of this build have the replay feature");
        return;
    }
    for bin in bins() {
        let dir = tempfile::tempdir().unwrap();
        // replay 付きの build なら読めて起動できる fixture（応答 0 件）を渡す。
        // 拒否の理由が「fixture が無い」ではなく「feature が無い」であることを stderr で確かめる
        let fixture = dir.path().join("replay.json");
        std::fs::write(&fixture, "[]").unwrap();
        let trap = Trap::new();
        let mut child = command(&bin, dir.path(), &trap.uri)
            .env("SUBAGENT_LLM_BACKEND", "replay")
            .env("SUBAGENT_LLM_REPLAY_FILE", &fixture)
            // stdin は最初から EOF（replay 付きの build は起動してすぐ終わり、exit 2 にはならない）
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn");
        let mut err = child.stderr.take().unwrap();
        let err_t = std::thread::spawn(move || {
            let mut s = String::new();
            let _ = err.read_to_string(&mut s);
            s
        });
        let status = wait_exit(&mut child, bin.agent);
        let err = err_t.join().unwrap();
        assert_eq!(
            status.code(),
            Some(2),
            "{}: replay backend: stderr {err:?}",
            bin.agent
        );
        assert!(
            err.contains(REPLAY_REJECTED),
            "{}: replay backend: stderr {err:?}",
            bin.agent
        );
        trap.assert_untouched(bin.agent);
    }
}

#[test]
fn version_flag_prints_the_bin_name_and_version() {
    let version = expected_version();
    for bin in bins() {
        let (status, out, err) = run_args(&bin, &["--version"]);
        assert_eq!(status.code(), Some(0), "{}: --version: {err}", bin.agent);
        assert_eq!(
            out.trim_end(),
            format!("{} {version}", bin.cargo_name),
            "{}: --version",
            bin.agent
        );
    }
}

#[test]
fn other_arguments_print_usage_and_exit_2_without_serving() {
    for bin in bins() {
        for args in [
            &["-V"][..],
            &["serve"],
            &["--version", "extra"],
            &["--help", "extra"],
            &["--HELP"],
            &[""],
        ] {
            let (status, out, err) = run_args(&bin, args);
            assert_eq!(status.code(), Some(2), "{}: {args:?}", bin.agent);
            assert!(out.is_empty(), "{}: {args:?}: stdout {out:?}", bin.agent);
            assert!(
                err.contains("Usage:") && err.contains(bin.cargo_name),
                "{}: {args:?}: stderr {err:?}",
                bin.agent
            );
        }
    }
}

#[test]
fn help_prints_usage_to_stdout_and_exits_0_without_serving() {
    for bin in bins() {
        for args in [&["--help"][..], &["-h"]] {
            let (status, out, err) = run_args(&bin, args);
            assert_eq!(status.code(), Some(0), "{}: {args:?}: {err}", bin.agent);
            assert!(
                out.starts_with(&format!("Usage: {} ", bin.cargo_name)),
                "{}: {args:?}: stdout {out:?}",
                bin.agent
            );
            assert!(err.is_empty(), "{}: {args:?}: stderr {err:?}", bin.agent);
        }
    }
}
