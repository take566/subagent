//! `McpServer` を公開 API だけで外から確かめる結合テスト（stdio・ネットワーク・LLM なし）
//!
//! `src/mcp.rs` の unit test（env の解釈・deadline・進捗・取り消し・同時実行数・execute の引数検証）
//! とは重ねず、ツール一覧の schema、direct tool / typed tool / `execute` の成功と失敗を見る。
//! stdio で bin を動かすテストは `tests/mcp_golden.rs`。

use async_trait::async_trait;
use rmcp::model::{CallToolResult, Tool as McpTool};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use subagent::core::call::CallCtx;
use subagent::core::tool::param_defs;
use subagent::mcp::{McpMode, McpServer};
use subagent::{
    AgentBase, BehaviorConfig, Error, InterfaceConfig, JsonMap, Result, RoleConfig, Subagent,
    SubagentConfig, Task, TaskMetrics, TaskResult, TaskStatus, Tool,
};

/// 引数をそのまま返す（`fail` なら "<name> failed" で失敗する）direct tool
struct DirectTool {
    name: &'static str,
    params: JsonMap,
    fail: bool,
    calls: AtomicUsize,
}

impl DirectTool {
    fn new(name: &'static str, fail: bool) -> Arc<Self> {
        Arc::new(DirectTool {
            name,
            params: param_defs(&[("text", "string", true), ("count", "number", false)]),
            fail,
            calls: AtomicUsize::new(0),
        })
    }
}

#[async_trait]
impl Tool for DirectTool {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "echo the params"
    }
    fn parameters(&self) -> &JsonMap {
        &self.params
    }
    async fn invoke(&self, params: JsonMap) -> Result<Value> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail {
            return Err(Error::other(format!("{} failed", self.name)));
        }
        Ok(Value::Object(params))
    }
}

/// 呼ばれた task / typed tool の引数を記録する agent
struct FakeAgent {
    base: AgentBase,
    typed: bool,
    tasks: Mutex<Vec<Task>>,
    typed_calls: Mutex<Vec<Value>>,
}

fn config(tools: &[&str]) -> SubagentConfig {
    SubagentConfig {
        id: "fake-1".into(),
        name: "fake".into(),
        version: "1".into(),
        role: RoleConfig {
            description: String::new(),
            capabilities: vec![],
            constraints: None,
        },
        interface: InterfaceConfig {
            input: vec![],
            output: vec![],
        },
        tools: tools.iter().map(|t| t.to_string()).collect(),
        behavior: BehaviorConfig::default(),
    }
}

impl FakeAgent {
    /// direct tool は `echo` と `boom`（config で許可）と `secret`（登録だけで許可しない）
    fn new(typed: bool) -> (Arc<Self>, Vec<Arc<DirectTool>>) {
        let tools = vec![
            DirectTool::new("echo", false),
            DirectTool::new("boom", true),
            DirectTool::new("secret", false),
        ];
        let dyn_tools: Vec<Arc<dyn Tool>> =
            tools.iter().map(|t| t.clone() as Arc<dyn Tool>).collect();
        let agent = Arc::new(FakeAgent {
            base: AgentBase::new(config(&["echo", "boom"]), dyn_tools),
            typed,
            tasks: Mutex::default(),
            typed_calls: Mutex::default(),
        });
        (agent, tools)
    }
}

fn typed_schema() -> JsonMap {
    let Value::Object(schema) = json!({
        "type": "object",
        "properties": {
            "q": { "type": "string" },
            "fail": { "type": "boolean" },
            "incomplete": { "type": "boolean" }
        },
        "required": ["q"],
        "additionalProperties": false
    }) else {
        unreachable!()
    };
    schema
}

#[async_trait]
impl Subagent for FakeAgent {
    fn base(&self) -> &AgentBase {
        &self.base
    }

    /// action が `explode` なら失敗、それ以外は action と parameters を返す
    async fn execute(&self, task: Task) -> Result<TaskResult> {
        self.tasks.lock().unwrap().push(task.clone());
        if task.action == "explode" {
            return Err(Error::other("explode failed"));
        }
        Ok(TaskResult {
            task_id: task.id,
            status: TaskStatus::Completed,
            result: Some(json!({ "action": task.action, "parameters": task.parameters })),
            error: None,
            confidence: None,
            metrics: Some(TaskMetrics::default()),
        })
    }

    fn typed_tool(&self) -> Option<McpTool> {
        self.typed
            .then(|| McpTool::new("fake", "fake typed tool", typed_schema()))
    }

    async fn call_typed(&self, args: Value, _ctx: CallCtx) -> Result<Value> {
        self.typed_calls.lock().unwrap().push(args.clone());
        if args["fail"] == true {
            return Err(Error::other("typed boom"));
        }
        if args["incomplete"] == true {
            return Err(Error::Incomplete {
                message: "stopped early".into(),
                partial: Box::new(json!({ "done": ["a"], "partial": true })),
            });
        }
        Ok(json!({ "q": args["q"] }))
    }
}

fn full_server() -> (McpServer, Arc<FakeAgent>, Vec<Arc<DirectTool>>) {
    let (agent, tools) = FakeAgent::new(true);
    let server = McpServer::new(agent.clone()).with_mode(McpMode::Full);
    (server, agent, tools)
}

fn as_json(r: &CallToolResult) -> Value {
    serde_json::to_value(r).unwrap()
}

fn text_of(r: &Value) -> &str {
    r["content"][0]["text"].as_str().unwrap()
}

fn is_ok(r: &Value) -> bool {
    r.get("isError").is_none_or(|v| v == false)
}

async fn call(server: &McpServer, name: &str, args: Value) -> Value {
    as_json(&server.call(name, args.as_object().cloned()).await)
}

fn names(server: &McpServer) -> Vec<String> {
    server
        .tool_list()
        .iter()
        .map(|t| t.name.to_string())
        .collect()
}

fn schema_of(server: &McpServer, name: &str) -> Value {
    let tools = server.tool_list();
    let tool = tools.iter().find(|t| t.name == name).unwrap();
    Value::Object((*tool.input_schema).clone())
}

/// tools/list で client に見える形（name / description / inputSchema）
fn tool_json(server: &McpServer, name: &str) -> Value {
    let tools = server.tool_list();
    serde_json::to_value(tools.iter().find(|t| t.name == name).unwrap()).unwrap()
}

#[test]
fn full_mode_lists_direct_tools_execute_and_typed_tool_with_schemas() {
    let (server, agent, _) = full_server();
    assert_eq!(server.mode(), McpMode::Full);
    // 登録順の direct tool、execute、typed tool の順
    assert_eq!(
        names(&server),
        ["echo", "boom", "secret", "execute", "fake"]
    );

    assert_eq!(tool_json(&server, "echo")["description"], "echo the params");
    assert_eq!(
        schema_of(&server, "echo"),
        json!({
            "type": "object",
            "properties": {
                "text": { "type": "string", "required": true },
                "count": { "type": "number", "required": false }
            }
        })
    );

    let execute = schema_of(&server, "execute");
    assert_eq!(execute["type"], "object");
    assert_eq!(execute["required"], json!(["action"]));
    let props = execute["properties"].as_object().unwrap();
    let keys: Vec<&str> = props.keys().map(String::as_str).collect();
    assert_eq!(keys, ["task_id", "action", "parameters"]);
    assert_eq!(props["parameters"]["type"], "object");

    // typed tool の schema はそのまま
    let typed = serde_json::to_value(agent.typed_tool().unwrap()).unwrap();
    assert_eq!(schema_of(&server, "fake"), Value::Object(typed_schema()));
    assert_eq!(tool_json(&server, "fake"), typed);
}

#[test]
fn hermes_mode_is_the_default_and_lists_only_the_typed_tool() {
    let (agent, _) = FakeAgent::new(true);
    let server = McpServer::new(agent);
    assert_eq!(server.mode(), McpMode::Hermes);
    assert_eq!(names(&server), ["fake"]);
    assert_eq!(schema_of(&server, "fake"), Value::Object(typed_schema()));
}

#[tokio::test]
async fn hermes_mode_without_typed_tool_lists_and_allows_nothing() {
    let (agent, tools) = FakeAgent::new(false);
    let server = McpServer::new(agent.clone());
    assert!(server.tool_list().is_empty());
    for name in ["fake", "echo", "execute"] {
        let r = call(&server, name, json!({ "q": "x", "action": "x" })).await;
        assert_eq!(r["isError"], true, "{name}: {r}");
        let text = text_of(&r);
        assert!(text.starts_with("Error: "), "{text}");
        assert!(text.contains("no tools"), "{text}");
    }
    assert!(agent.tasks.lock().unwrap().is_empty());
    assert!(tools.iter().all(|t| t.calls.load(Ordering::SeqCst) == 0));
}

#[tokio::test]
async fn typed_call_returns_the_agent_result_as_json_text() {
    let (agent, _) = FakeAgent::new(true);
    let server = McpServer::new(agent.clone());
    let r = call(&server, "fake", json!({ "q": "x" })).await;
    assert!(is_ok(&r), "{r}");
    let body: Value = serde_json::from_str(text_of(&r)).unwrap();
    assert_eq!(body, json!({ "q": "x" }));
    assert_eq!(*agent.typed_calls.lock().unwrap(), [json!({ "q": "x" })]);
}

#[tokio::test]
async fn typed_call_rejects_schema_invalid_args_without_calling_the_agent() {
    let (agent, _) = FakeAgent::new(true);
    let server = McpServer::new(agent.clone());
    for args in [json!({}), json!({ "q": "x", "extra": 1 })] {
        let r = call(&server, "fake", args.clone()).await;
        assert_eq!(r["isError"], true, "{args}: {r}");
        assert!(
            text_of(&r).starts_with("Error: Invalid arguments"),
            "{args}: {r}"
        );
    }
    assert!(agent.typed_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn typed_call_agent_error_becomes_an_error_result() {
    let (agent, _) = FakeAgent::new(true);
    let server = McpServer::new(agent);
    let r = call(&server, "fake", json!({ "q": "x", "fail": true })).await;
    assert_eq!(r["isError"], true, "{r}");
    assert_eq!(text_of(&r), "Error: typed boom");
    assert!(r["structuredContent"].is_null(), "{r}");
}

#[tokio::test]
async fn typed_call_incomplete_carries_the_partial_result() {
    let (agent, _) = FakeAgent::new(true);
    let server = McpServer::new(agent);
    let r = call(&server, "fake", json!({ "q": "x", "incomplete": true })).await;
    assert_eq!(r["isError"], true, "{r}");
    assert_eq!(text_of(&r), "Error: stopped early");
    let partial = json!({ "done": ["a"], "partial": true });
    assert_eq!(r["structuredContent"], partial, "{r}");
    // structuredContent を読まない client 向けの 2 つ目の text
    let second: Value = serde_json::from_str(r["content"][1]["text"].as_str().unwrap()).unwrap();
    assert_eq!(second, partial);
}

#[tokio::test]
async fn unknown_or_not_allowed_tool_in_full_mode_is_an_error() {
    let (server, _, tools) = full_server();
    let r = call(&server, "nope", json!({})).await;
    assert_eq!(r["isError"], true, "{r}");
    let text = text_of(&r);
    assert!(text.starts_with("Error: "), "{text}");
    assert!(text.contains("Tool nope not available"), "{text}");

    // 登録はあるが config.tools に無いツールは呼ばない
    let r = call(&server, "secret", json!({})).await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(text_of(&r).contains("is not allowed"), "{r}");
    assert_eq!(tools[2].calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn missing_arguments_is_an_error() {
    let (server, agent, tools) = full_server();
    for name in ["echo", "execute", "fake"] {
        let r = as_json(&server.call(name, None).await);
        assert_eq!(r["isError"], true, "{name}: {r}");
        assert_eq!(text_of(&r), "Error: Missing arguments", "{name}");
    }
    assert_eq!(tools[0].calls.load(Ordering::SeqCst), 0);
    assert!(agent.tasks.lock().unwrap().is_empty());
    assert!(agent.typed_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn direct_tool_success_and_failure_in_full_mode() {
    let (server, _, tools) = full_server();
    let args = json!({ "text": "hi", "count": 2 });
    let r = call(&server, "echo", args.clone()).await;
    assert!(is_ok(&r), "{r}");
    let body: Value = serde_json::from_str(text_of(&r)).unwrap();
    assert_eq!(body, args);
    assert_eq!(tools[0].calls.load(Ordering::SeqCst), 1);

    let r = call(&server, "boom", json!({ "text": "hi" })).await;
    assert_eq!(r["isError"], true, "{r}");
    let text = text_of(&r);
    assert!(text.starts_with("Error: "), "{text}");
    assert!(text.contains("boom failed"), "{text}");
    assert_eq!(tools[1].calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn execute_returns_the_task_result() {
    let (server, agent, _) = full_server();
    let r = call(
        &server,
        "execute",
        json!({ "task_id": "t-42", "action": "do", "parameters": { "a": 1 } }),
    )
    .await;
    assert!(is_ok(&r), "{r}");
    let body: Value = serde_json::from_str(text_of(&r)).unwrap();
    assert_eq!(body["taskId"], "t-42");
    assert_eq!(body["status"], "completed");
    assert_eq!(body["result"]["action"], "do");
    assert_eq!(body["result"]["parameters"], json!({ "a": 1 }));
    assert_eq!(agent.tasks.lock().unwrap()[0].id, "t-42");
}

#[tokio::test]
async fn execute_without_task_id_generates_one() {
    let (server, _, _) = full_server();
    let r = call(&server, "execute", json!({ "action": "do" })).await;
    assert!(is_ok(&r), "{r}");
    let body: Value = serde_json::from_str(text_of(&r)).unwrap();
    let id = body["taskId"].as_str().unwrap();
    assert!(id.starts_with("task-"), "{id}");
    assert_eq!(body["result"]["parameters"], json!({}));
}

#[tokio::test]
async fn execute_agent_error_becomes_an_error_result() {
    let (server, agent, _) = full_server();
    let r = call(&server, "execute", json!({ "action": "explode" })).await;
    assert_eq!(r["isError"], true, "{r}");
    let text = text_of(&r);
    assert!(text.starts_with("Error: "), "{text}");
    assert!(text.contains("explode failed"), "{text}");
    assert_eq!(agent.tasks.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn execute_is_rejected_in_hermes_mode() {
    let (agent, _) = FakeAgent::new(true);
    let server = McpServer::new(agent.clone());
    let r = call(&server, "execute", json!({ "action": "do" })).await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(text_of(&r).starts_with("Error: "), "{r}");
    assert!(agent.tasks.lock().unwrap().is_empty());
}
