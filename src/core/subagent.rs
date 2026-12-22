//! Subagent 基本トレイトと共通状態
//!
//! TS 版の抽象クラス `Subagent extends EventEmitter` を、
//! 共通の状態・ツール・イベント配信を持つ [`AgentBase`] と、
//! 各エージェントが実装する [`Subagent`] トレイトに分けている。

use crate::core::call::CallCtx;
use crate::core::tool::{Tool, ToolRegistry};
use crate::error::{Error, Result};
use crate::types::{
    AgentStatus, JsonMap, ProgressReport, SubagentConfig, SubagentContextState, SubagentMetrics,
    SubagentState, Task, TaskMetrics, TaskResult, TaskStatus, now_iso,
};
use crate::utils::error_handler::ErrorHandler;
use crate::utils::logger::{LogContext, LogFields, Logger};
use async_trait::async_trait;
use rmcp::model::Tool as McpTool;
use serde_json::{Value, json};
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;
use tokio::sync::broadcast;

tokio::task_local! {
    /// [`AgentBase::run_task`] で実行中のタスクの task_id / correlation_id。
    /// 同じエージェントで複数タスクが並行して動いてもタスクごとに分かれる（take566/subagent#69）。
    static CURRENT_LOG_CONTEXT: LogContext;
}

/// Subagent が発行するイベント（TS の `progress` / `status_changed`）
#[derive(Debug, Clone, PartialEq)]
pub enum SubagentEvent {
    Progress {
        agent_id: String,
        report: ProgressReport,
    },
    StatusChanged {
        agent_id: String,
        status: AgentStatus,
    },
}

/// エージェント1つ分の共通部分
pub struct AgentBase {
    config: SubagentConfig,
    tools: ToolRegistry,
    state: Mutex<SubagentState>,
    events: broadcast::Sender<SubagentEvent>,
    listeners: Mutex<Vec<broadcast::Sender<SubagentEvent>>>,
    pub logger: Logger,
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // パニックで poison されても状態は読み書きできるようにする
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl AgentBase {
    pub fn new(config: SubagentConfig, tools: Vec<Arc<dyn Tool>>) -> Self {
        let mut registry = ToolRegistry::new();
        for t in tools {
            registry.register(t);
        }
        let state = SubagentState {
            id: config.id.clone(),
            status: AgentStatus::Idle,
            current_task: None,
            context: SubagentContextState {
                memory: Default::default(),
                history: vec![],
                shared_context: None,
            },
            metrics: SubagentMetrics {
                tasks_completed: 0,
                avg_duration: 0.0,
                success_rate: 1.0,
            },
        };
        let (events, _) = broadcast::channel(256);
        AgentBase {
            logger: Logger::new(config.id.clone()),
            config,
            tools: registry,
            state: Mutex::new(state),
            events,
            listeners: Mutex::new(vec![]),
        }
    }

    pub fn id(&self) -> &str {
        &self.config.id
    }

    pub fn name(&self) -> &str {
        &self.config.name
    }

    /// イベントを購読
    pub fn subscribe(&self) -> broadcast::Receiver<SubagentEvent> {
        self.events.subscribe()
    }

    /// イベントの転送先を追加（Orchestrator が使う）
    ///
    /// 同じ channel の sender は 1 度しか登録しない（[`broadcast::Sender::same_channel`] で比べる）。
    /// 同じ Subagent を同じ Orchestrator に登録し直してもイベントは重複して転送されない
    /// （take566/subagent#108）。別の channel なら従来どおりそれぞれに転送する。
    pub fn add_listener(&self, sender: broadcast::Sender<SubagentEvent>) {
        let mut listeners = lock(&self.listeners);
        if !listeners.iter().any(|l| l.same_channel(&sender)) {
            listeners.push(sender);
        }
    }

    /// イベントの転送先を外す（Orchestrator が使う）
    ///
    /// `sender` と同じ channel の listener を全て外す（[`broadcast::Sender::same_channel`] で比べる）。
    /// 同じ id の別インスタンスで置き換えられた古い Subagent のイベントが
    /// 転送され続けないようにする（take566/subagent#114）。
    pub fn remove_listener(&self, sender: &broadcast::Sender<SubagentEvent>) {
        lock(&self.listeners).retain(|l| !l.same_channel(sender));
    }

    fn emit(&self, event: SubagentEvent) {
        for l in lock(&self.listeners).iter() {
            let _ = l.send(event.clone());
        }
        let _ = self.events.send(event);
    }

    /// ツールを呼び出し
    ///
    /// ログには [`Self::task_logger`] で task_id / correlation_id / status / duration を付ける。
    ///
    /// [`Self::run_task`] の中から呼べば、同じエージェントで複数タスクが並行して動いても
    /// 呼び出し元のタスクの task_id / correlation_id が載る（take566/subagent#69）。
    pub async fn call_tool(&self, name: &str, params: JsonMap) -> Result<Value> {
        let tool = self
            .tools
            .get(name)
            .ok_or_else(|| Error::ToolNotAvailable {
                tool: name.into(),
                agent: self.config.name.clone(),
            })?;
        if !self.config.tools.iter().any(|t| t == name) {
            return Err(Error::ToolNotAllowed {
                tool: name.into(),
                agent: self.config.name.clone(),
            });
        }
        let log = self.task_logger();
        let started = Instant::now();
        log.debug(
            &format!("Calling tool: {name}"),
            Some(&json!({ "params": params })),
        );
        match tool.invoke(params).await {
            Ok(result) => {
                log.debug_with(
                    &format!("Tool {name} completed"),
                    Some(&json!({ "result": result })),
                    &LogFields::new("completed", elapsed_ms(started)),
                );
                Ok(result)
            }
            Err(e) => {
                log.error_with(
                    &format!("Tool {name} failed"),
                    Some(&json!({ "error": e.to_string() })),
                    &LogFields::new("failed", elapsed_ms(started)),
                );
                Err(e)
            }
        }
    }

    /// 実行中タスクの task_id / correlation_id を載せたロガー（TS の `taskLogger()`）
    ///
    /// [`Self::run_task`] の中では、そのタスクの値を task-local から取る。並列実行中でも
    /// 別タスクの値は載らない（take566/subagent#69）。`run_task` の外（`invoke_tool` や
    /// 直接の呼び出し）では `current_task` の値を使い、無ければ task_id を付けない。
    pub fn task_logger(&self) -> Logger {
        if let Ok(ctx) = CURRENT_LOG_CONTEXT.try_with(|c| c.clone()) {
            return self.logger.child(ctx);
        }
        match &lock(&self.state).current_task {
            Some(task) => self.logger.child(LogContext::task(
                task.id.clone(),
                task.metadata
                    .as_ref()
                    .and_then(|m| m.correlation_id.clone()),
            )),
            None => self.logger.clone(),
        }
    }

    /// 指定 task_id のロガー。current_task と同じタスクなら correlation_id も載せる
    fn logger_for_task(&self, task_id: &str) -> Logger {
        let correlation_id = lock(&self.state)
            .current_task
            .as_ref()
            .filter(|t| t.id == task_id)
            .and_then(|t| t.metadata.as_ref())
            .and_then(|m| m.correlation_id.clone());
        self.logger.child(LogContext::task(task_id, correlation_id))
    }

    /// 進捗を報告。並列実行でも正しいタスクに紐づくよう task_id を明示的に受け取る。
    ///
    /// progress は 0〜1 に丸め、有限数でない値（NaN / ±Infinity）は 0 として扱う
    /// （A2A は有限数を要求する。take566/subagent#51）。ログと report は同じ丸めた値を使う。
    pub fn report_progress(&self, task_id: &str, progress: f64, message: &str) {
        let progress = if progress.is_finite() {
            progress.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let report = ProgressReport {
            task_id: task_id.into(),
            progress,
            message: message.into(),
            timestamp: now_iso(),
        };
        self.logger_for_task(task_id).info(
            &format!("Progress: {}%", (progress * 100.0).round() as i64),
            Some(&json!({ "message": message })),
        );
        self.emit(SubagentEvent::Progress {
            agent_id: self.config.id.clone(),
            report,
        });
    }

    /// 状態を更新
    pub fn update_status(&self, status: AgentStatus) {
        lock(&self.state).status = status;
        self.emit(SubagentEvent::StatusChanged {
            agent_id: self.config.id.clone(),
            status,
        });
    }

    fn set_current_task(&self, task: Option<Task>) {
        lock(&self.state).current_task = task;
    }

    pub fn set_memory(&self, key: impl Into<String>, value: Value) {
        lock(&self.state).context.memory.insert(key.into(), value);
    }

    pub fn get_memory(&self, key: &str) -> Option<Value> {
        lock(&self.state).context.memory.get(key).cloned()
    }

    /// 履歴に追加してメトリクスを更新
    pub fn add_to_history(&self, result: TaskResult) {
        let mut state = lock(&self.state);
        let duration = result.metrics.as_ref().map(|m| m.duration_ms).unwrap_or(0);
        state.context.history.push(result);

        let m = &mut state.metrics;
        m.tasks_completed += 1;
        // TS: `if (result.metrics?.duration_ms)` — 0ms は平均に含めない
        if duration > 0 {
            let total = m.avg_duration * (m.tasks_completed - 1) as f64 + duration as f64;
            m.avg_duration = total / m.tasks_completed as f64;
        }
        let success = state
            .context
            .history
            .iter()
            .filter(|r| r.status == TaskStatus::Completed)
            .count();
        state.metrics.success_rate = success as f64 / state.metrics.tasks_completed as f64;
    }

    /// 現在の状態のスナップショット
    pub fn get_state(&self) -> SubagentState {
        lock(&self.state).clone()
    }

    pub fn get_config(&self) -> &SubagentConfig {
        &self.config
    }

    pub fn get_available_tools(&self) -> Vec<String> {
        self.tools.get_names()
    }

    pub fn get_tool(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name)
    }

    /// ツールを呼び出し（MCP 統合用）。1 回の呼び出しを 1 タスクとして扱う（[`Self::begin_task`]）
    pub async fn invoke_tool(&self, name: &str, params: JsonMap) -> Result<Value> {
        self.begin_task();
        self.call_tool(name, params).await
    }

    /// 全ツールにタスクの始まりを知らせる（sandbox の書き込み件数の上限はタスクごと）
    pub fn begin_task(&self) {
        for tool in self.tools.get_all() {
            tool.begin_task();
        }
    }

    /// 全エージェント共通のタスク実行ライフサイクル。
    ///
    /// 状態を running にし、`body` を実行して成功なら completed の結果を、
    /// 失敗なら failed の結果を履歴に積んでからエラーを返す（TS 版と同じ挙動）。
    /// `body` は `(result, confidence, tools_called)` を返す。
    pub async fn run_task<F, Fut>(
        &self,
        task: &Task,
        error_handler: &ErrorHandler,
        error_code: &str,
        body: F,
    ) -> Result<TaskResult>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<(Value, f64, u64)>>,
    {
        let start = Instant::now();
        self.update_status(AgentStatus::Running);
        self.set_current_task(Some(task.clone()));
        self.begin_task();

        // future が途中で drop された（キャンセルされた）場合に状態を戻す
        let mut guard = CancelGuard {
            base: self,
            task_id: &task.id,
            armed: true,
        };
        let ctx = LogContext::task(task.id.clone(), task.correlation_id().map(str::to_string));
        let outcome = CURRENT_LOG_CONTEXT.scope(ctx, body()).await;
        guard.armed = false;
        let duration_ms = start.elapsed().as_millis() as u64;

        match outcome {
            Ok((value, confidence, tools_called)) => {
                let result = TaskResult {
                    task_id: task.id.clone(),
                    status: TaskStatus::Completed,
                    result: Some(value),
                    error: None,
                    confidence: Some(confidence),
                    metrics: Some(TaskMetrics {
                        duration_ms,
                        tools_called: Some(tools_called),
                        ..Default::default()
                    }),
                };
                self.add_to_history(result.clone());
                self.update_status(AgentStatus::Completed);
                self.set_current_task(None);
                Ok(result)
            }
            Err(e) => {
                let failed = TaskResult {
                    task_id: task.id.clone(),
                    status: TaskStatus::Failed,
                    result: None,
                    error: Some(error_handler.create_error_info(&e, error_code)),
                    confidence: None,
                    metrics: Some(TaskMetrics {
                        duration_ms,
                        ..Default::default()
                    }),
                };
                self.add_to_history(failed);
                self.update_status(AgentStatus::Failed);
                self.set_current_task(None);
                Err(e)
            }
        }
    }
}

struct CancelGuard<'a> {
    base: &'a AgentBase,
    task_id: &'a str,
    armed: bool,
}

impl Drop for CancelGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.base.logger_for_task(self.task_id).warn_with(
                "Task cancelled before completion",
                None,
                &LogFields::status("cancelled"),
            );
            self.base.set_current_task(None);
            self.base.update_status(AgentStatus::Idle);
        }
    }
}

/// Subagent（各エージェントが実装する）
#[async_trait]
pub trait Subagent: Send + Sync {
    fn base(&self) -> &AgentBase;

    /// タスクを実行（Orchestrator と MCP の `execute` が使う）
    async fn execute(&self, task: Task) -> Result<TaskResult>;

    /// MCP で公開する typed tool（name / description / inputSchema）。無ければ None。
    ///
    /// inputSchema は `additionalProperties: false` と `required` を持つ object。server は
    /// [`Self::call_typed`] を呼ぶ前にこの schema で引数を確かめる。
    fn typed_tool(&self) -> Option<McpTool> {
        None
    }

    /// typed tool を実行する。`args` は [`Self::typed_tool`] の schema を通ったもの。
    ///
    /// LLM が未設定なら [`crate::llm::LlmError::NotConfigured`] を返す（mock の出力は返さない）。
    /// `ctx.deadline` までに止まって結果（途中の結果を含む）を返す。server はその少し後の本来の
    /// deadline と `ctx.cancel` で打ち切る（future は drop される）。
    async fn call_typed(&self, args: Value, ctx: CallCtx) -> Result<Value> {
        let _ = (args, ctx);
        Err(Error::other(format!(
            "{} has no typed tool",
            self.get_config().name
        )))
    }

    fn id(&self) -> &str {
        self.base().id()
    }

    fn get_config(&self) -> &SubagentConfig {
        self.base().get_config()
    }

    fn get_state(&self) -> SubagentState {
        self.base().get_state()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{BehaviorConfig, InterfaceConfig, RoleConfig};

    fn base() -> AgentBase {
        AgentBase::new(
            SubagentConfig {
                id: "a".into(),
                name: "A".into(),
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
                tools: vec![],
                behavior: BehaviorConfig::default(),
            },
            vec![],
        )
    }

    fn res(status: TaskStatus, ms: u64) -> TaskResult {
        TaskResult {
            task_id: "t".into(),
            status,
            result: None,
            error: None,
            confidence: None,
            metrics: Some(TaskMetrics {
                duration_ms: ms,
                ..Default::default()
            }),
        }
    }

    #[test]
    fn metrics_update() {
        let b = base();
        b.add_to_history(res(TaskStatus::Completed, 100));
        b.add_to_history(res(TaskStatus::Failed, 300));
        let s = b.get_state();
        assert_eq!(s.metrics.tasks_completed, 2);
        assert_eq!(s.metrics.avg_duration, 200.0);
        assert_eq!(s.metrics.success_rate, 0.5);
    }

    #[tokio::test]
    async fn unknown_tool_errors() {
        let b = base();
        let e = b.call_tool("nope", JsonMap::new()).await.unwrap_err();
        assert_eq!(e.to_string(), "Tool nope not available for A");
    }

    struct EchoTool {
        params: JsonMap,
        fail: bool,
    }

    #[async_trait]
    impl Tool for EchoTool {
        fn name(&self) -> &str {
            if self.fail { "broken" } else { "echo" }
        }
        fn description(&self) -> &str {
            ""
        }
        fn parameters(&self) -> &JsonMap {
            &self.params
        }
        async fn invoke(&self, params: JsonMap) -> Result<Value> {
            if self.fail {
                Err(Error::other("boom"))
            } else {
                Ok(Value::Object(params))
            }
        }
    }

    /// echo / broken ツールを持ち、ログを sink に貯める base
    fn logging_base() -> (AgentBase, crate::utils::logger::LogSink) {
        let mut config = base().get_config().clone();
        config.tools = vec!["echo".into(), "broken".into()];
        let tools: Vec<Arc<dyn Tool>> = vec![
            Arc::new(EchoTool {
                params: JsonMap::new(),
                fail: false,
            }),
            Arc::new(EchoTool {
                params: JsonMap::new(),
                fail: true,
            }),
        ];
        let mut b = AgentBase::new(config, tools);
        let (logger, sink) =
            Logger::capturing(Some("a".into()), crate::utils::logger::LogLevel::Debug);
        b.logger = logger;
        (b, sink)
    }

    fn task_with_correlation(id: &str, corr: Option<&str>) -> Task {
        let mut t = Task::new(id, "x", json!({}));
        t.metadata = Some(crate::types::TaskMetadata {
            correlation_id: corr.map(str::to_string),
            ..Default::default()
        });
        t
    }

    fn entries(sink: &crate::utils::logger::LogSink) -> Vec<Value> {
        sink.lock()
            .unwrap()
            .iter()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect()
    }

    /// TS #44: ツール呼び出しのログに task_id / correlation_id / status / duration が載る
    #[tokio::test]
    async fn tool_logs_carry_task_context_status_and_duration() {
        let (b, sink) = logging_base();
        b.set_current_task(Some(task_with_correlation("t1", Some("c1"))));
        b.call_tool("echo", JsonMap::new()).await.unwrap();
        b.call_tool("broken", JsonMap::new()).await.unwrap_err();

        let es = entries(&sink);
        assert_eq!(es.len(), 4, "{es:?}");
        for e in &es {
            assert_eq!(e["agent_id"], "a");
            assert_eq!(e["task_id"], "t1");
            assert_eq!(e["correlation_id"], "c1");
        }
        assert_eq!(es[0]["message"], "Calling tool: echo");
        assert!(es[0].get("status").is_none());
        assert_eq!(es[1]["message"], "Tool echo completed");
        assert_eq!(es[1]["status"], "completed");
        assert!(es[1]["duration"].is_u64());
        assert_eq!(es[3]["message"], "Tool broken failed");
        assert_eq!(es[3]["level"], "ERROR");
        assert_eq!(es[3]["status"], "failed");
        assert!(es[3]["duration"].is_u64());
    }

    #[tokio::test]
    async fn tool_logs_without_current_task_have_no_task_id() {
        let (b, sink) = logging_base();
        b.call_tool("echo", JsonMap::new()).await.unwrap();
        let es = entries(&sink);
        assert!(es.iter().all(|e| e.get("task_id").is_none()), "{es:?}");
        assert_eq!(es[1]["status"], "completed");
    }

    /// take566/subagent#69: 同じエージェントで並行して動くタスクのツールログに、
    /// 別タスクの task_id / correlation_id が載らない
    #[tokio::test]
    async fn concurrent_run_task_tool_logs_carry_own_task_context() {
        use tokio::sync::oneshot;

        let (b, sink) = logging_base();
        let b = &b;
        let handler = ErrorHandler::new(Default::default(), Logger::new("test"));
        let t1 = task_with_correlation("t1", Some("c1"));
        let t2 = task_with_correlation("t2", Some("c2"));
        let (t1_started_tx, t1_started_rx) = oneshot::channel::<()>();
        let (t2_started_tx, t2_started_rx) = oneshot::channel::<()>();
        let (t1_done_tx, t1_done_rx) = oneshot::channel::<()>();

        // t1 開始 → t2 開始（current_task が t2 になる）→ t1 がツールを呼ぶ
        // → t1 完了（current_task が None になる）→ t2 がツールを呼ぶ
        let (r1, r2) = tokio::join!(
            b.run_task(&t1, &handler, "E", || async move {
                t1_started_tx.send(()).unwrap();
                t2_started_rx.await.unwrap();
                let mut p = JsonMap::new();
                p.insert("from".into(), json!("t1"));
                b.call_tool("echo", p.clone()).await.unwrap();
                b.call_tool("broken", p).await.unwrap_err();
                t1_done_tx.send(()).unwrap();
                Ok::<_, Error>((json!({}), 1.0, 2))
            }),
            b.run_task(&t2, &handler, "E", || async move {
                t1_started_rx.await.unwrap();
                t2_started_tx.send(()).unwrap();
                t1_done_rx.await.unwrap();
                let mut p = JsonMap::new();
                p.insert("from".into(), json!("t2"));
                b.call_tool("echo", p.clone()).await.unwrap();
                b.call_tool("broken", p).await.unwrap_err();
                Ok::<_, Error>((json!({}), 1.0, 2))
            }),
        );
        r1.unwrap();
        r2.unwrap();

        let es = entries(&sink);
        let tool_logs: Vec<&Value> = es
            .iter()
            .filter(|e| {
                let m = e["message"].as_str().unwrap();
                m.starts_with("Calling tool") || m.starts_with("Tool ")
            })
            .collect();
        assert_eq!(tool_logs.len(), 8, "{es:?}");
        let mut calls = vec![];
        for e in &tool_logs {
            let m = e["message"].as_str().unwrap();
            if m.starts_with("Calling tool") {
                calls.push(e["data"]["params"]["from"].as_str().unwrap());
            }
        }
        assert_eq!(calls, ["t1", "t1", "t2", "t2"], "{es:?}");
        // 1 回の呼び出しは「Calling tool」と「completed / failed」の 2 行
        for (pair, from) in tool_logs.chunks(2).zip(calls) {
            let corr = if from == "t1" { "c1" } else { "c2" };
            for e in pair {
                assert_eq!(e["task_id"], from, "{e:?}");
                assert_eq!(e["correlation_id"], corr, "{e:?}");
            }
        }
        assert_eq!(tool_logs[3]["message"], "Tool broken failed");
        assert_eq!(tool_logs[3]["status"], "failed");
        assert_eq!(tool_logs[7]["message"], "Tool broken failed");
        assert_eq!(tool_logs[7]["status"], "failed");
    }

    #[test]
    fn progress_log_carries_task_context() {
        let (b, sink) = logging_base();
        b.set_current_task(Some(task_with_correlation("t1", Some("c1"))));
        b.report_progress("t1", 0.5, "half");
        // 並列実行で current_task と違う task の進捗なら correlation_id は付けない
        b.report_progress("t2", 0.5, "other");
        let es = entries(&sink);
        assert_eq!(es[0]["task_id"], "t1");
        assert_eq!(es[0]["correlation_id"], "c1");
        assert_eq!(es[0]["message"], "Progress: 50%");
        assert_eq!(es[1]["task_id"], "t2");
        assert!(es[1].get("correlation_id").is_none());
    }

    /// take566/subagent#51: report とログは同じ丸めた値を使い、有限数でない値は 0 にする
    #[test]
    fn progress_is_clamped_and_non_finite_becomes_zero() {
        let cases = [
            (-1.0, 0.0, "Progress: 0%"),
            (-0.2, 0.0, "Progress: 0%"),
            (0.0, 0.0, "Progress: 0%"),
            (0.5, 0.5, "Progress: 50%"),
            (1.0, 1.0, "Progress: 100%"),
            (1.5, 1.0, "Progress: 100%"),
            (f64::NAN, 0.0, "Progress: 0%"),
            (f64::INFINITY, 0.0, "Progress: 0%"),
            (f64::NEG_INFINITY, 0.0, "Progress: 0%"),
        ];
        for (input, want, want_log) in cases {
            let (b, sink) = logging_base();
            let mut rx = b.subscribe();
            b.report_progress("t1", input, "m");
            match rx.try_recv().unwrap() {
                SubagentEvent::Progress { report, .. } => {
                    assert!(report.progress.is_finite(), "input {input}");
                    assert_eq!(report.progress, want, "input {input}");
                }
                e => panic!("unexpected {e:?}"),
            }
            let es = entries(&sink);
            assert_eq!(es[0]["message"], want_log, "input {input}");
        }
    }

    #[test]
    fn events_reach_listener() {
        let b = base();
        let (tx, mut rx) = broadcast::channel(8);
        b.add_listener(tx);
        b.update_status(AgentStatus::Running);
        b.report_progress("t1", 1.5, "done");
        assert_eq!(
            rx.try_recv().unwrap(),
            SubagentEvent::StatusChanged {
                agent_id: "a".into(),
                status: AgentStatus::Running
            }
        );
        match rx.try_recv().unwrap() {
            SubagentEvent::Progress { report, .. } => {
                assert_eq!(report.task_id, "t1");
                assert_eq!(report.progress, 1.0);
            }
            e => panic!("unexpected {e:?}"),
        }
    }
}
