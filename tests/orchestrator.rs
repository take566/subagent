//! Orchestrator の結合テスト

use serde_json::{Value, json};
use std::sync::Arc;
use subagent::{
    AgentStatus, CodeGenAgent, DocumentAgent, ExecutionPattern, Orchestrator, ResearchAgent,
    ReviewAgent, Subagent, SubagentEvent, Task, TaskContext, TaskStatus,
};

/// 出力先を一時ディレクトリにした既定構成
fn orchestrator(dir: &std::path::Path) -> Orchestrator {
    let mut o = Orchestrator::new();
    o.register_subagent(Arc::new(ResearchAgent::new()));
    o.register_subagent(Arc::new(CodeGenAgent::with_options(
        CodeGenAgent::default_config(),
        Some(dir.to_path_buf()),
    )));
    o.register_subagent(Arc::new(ReviewAgent::new()));
    o.register_subagent(Arc::new(DocumentAgent::with_options(
        DocumentAgent::default_config(),
        Some(dir.to_path_buf()),
    )));
    o
}

fn with_parent(mut t: Task, parent: &str) -> Task {
    t.context = Some(TaskContext {
        parent_task: Some(parent.into()),
        ..Default::default()
    });
    t
}

#[tokio::test]
async fn single_research_task() {
    let dir = tempfile::tempdir().unwrap();
    let o = orchestrator(dir.path());
    let r = o
        .execute(
            Task::new(
                "r1",
                "research",
                json!({ "query": "CI/CD", "depth": "detailed" }),
            ),
            None,
        )
        .await
        .unwrap();
    assert!(r.success);
    assert_eq!(r.results[0].status, TaskStatus::Completed);
    let combined = &r.aggregated["combined"];
    assert_eq!(combined["confidence"], json!(0.5));
    assert!(
        combined["summary"]
            .as_str()
            .unwrap()
            .starts_with("「CI/CD」に関する調査結果")
    );
}

#[tokio::test]
async fn parallel_writes_into_base_dir() {
    let dir = tempfile::tempdir().unwrap();
    let o = orchestrator(dir.path());
    let r = o
        .execute(
            vec![
                Task::new("p1", "research", json!({ "query": "Rust" })),
                Task::new(
                    "p2",
                    "document",
                    json!({ "content": "# T", "format": "markdown" }),
                ),
                Task::new("p3", "codegen", json!({ "specification": "util" })),
            ],
            Some(ExecutionPattern::Parallel),
        )
        .await
        .unwrap();
    assert!(r.success);
    assert_eq!(r.metrics.success_count, 3);
    assert!(dir.path().join("generated.ts").exists());
    assert!(dir.path().join("generated.ts.test.ts").exists());
    let doc = r.results[1].result.as_ref().unwrap()["document_path"]
        .as_str()
        .unwrap()
        .to_string();
    // document_path は base_dir からの相対 path
    assert!(doc.starts_with("docs/") && doc.ends_with(".md"), "{doc}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join(&doc)).unwrap(),
        "# T"
    );
}

#[tokio::test]
async fn parallel_failure_lets_others_finish() {
    let dir = tempfile::tempdir().unwrap();
    let o = orchestrator(dir.path());
    let codegen = o.get_subagent("codegen-001").unwrap();
    let err = o
        .execute(
            vec![
                // document は content 必須 → 失敗
                Task::new("bad", "document", json!({})),
                Task::new("ok", "codegen", json!({ "specification": "x" })),
            ],
            Some(ExecutionPattern::Parallel),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("content"));
    // 失敗しても他のタスクは最後まで実行され、状態も戻っている
    assert_eq!(codegen.get_state().status, AgentStatus::Completed);
    assert!(codegen.get_state().current_task.is_none());
    assert!(dir.path().join("generated.ts").exists());
    assert!(o.active_task_ids().is_empty());
}

#[tokio::test]
async fn sequential_passes_previous_results() {
    let dir = tempfile::tempdir().unwrap();
    let o = orchestrator(dir.path());
    let r = o
        .execute(
            vec![
                with_parent(
                    Task::new("s2", "codegen", json!({ "specification": "client" })),
                    "s1",
                ),
                Task::new("s1", "research", json!({ "query": "API" })),
            ],
            None, // parent_task があるので sequential が自動選択される
        )
        .await
        .unwrap();
    let ids: Vec<_> = r.results.iter().map(|x| x.task_id.as_str()).collect();
    assert_eq!(ids, vec!["s1", "s2"]);
    let chain = r.aggregated["chain"].as_array().unwrap();
    assert_eq!(chain.len(), 2);
    assert!(r.aggregated["final_result"]["files"].is_array());
}

#[tokio::test]
async fn hierarchical_parent_first() {
    let dir = tempfile::tempdir().unwrap();
    let o = orchestrator(dir.path());
    let r = o
        .execute(
            vec![
                Task::new("root", "research", json!({ "query": "x" })),
                with_parent(
                    Task::new("c1", "codegen", json!({ "specification": "a" })),
                    "root",
                ),
                with_parent(
                    Task::new("c2", "review", json!({ "source_code": "let a = 1;" })),
                    "root",
                ),
            ],
            Some(ExecutionPattern::Hierarchical),
        )
        .await
        .unwrap();
    assert_eq!(r.results[0].task_id, "root");
    assert!(r.aggregated["parent"]["summary"].is_string());
    // TS #36: hierarchical の集約は親の task_id も返す（dependencies が無くても先頭を親として返る）
    assert_eq!(r.aggregated["parent_task_id"], "root");
    assert_eq!(r.aggregated["children"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn conditional_skips_false_conditions() {
    let dir = tempfile::tempdir().unwrap();
    let o = orchestrator(dir.path());
    let r = o
        .execute(
            vec![
                Task::new("c1", "research", json!({ "query": "x" })),
                Task::new(
                    "c2",
                    "review",
                    json!({ "source_code": "x", "condition": "previous.results.length > 5" }),
                ),
                Task::new(
                    "c3",
                    "review",
                    json!({ "source_code": "x", "condition": "previous.success" }),
                ),
            ],
            None, // condition があるので conditional が自動選択される
        )
        .await
        .unwrap();
    let ids: Vec<_> = r.results.iter().map(|x| x.task_id.as_str()).collect();
    assert_eq!(ids, vec!["c1", "c3"]);
    assert_eq!(r.aggregated["executed"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn unknown_action_and_empty_sequential_are_errors() {
    let dir = tempfile::tempdir().unwrap();
    let o = orchestrator(dir.path());
    let e = o
        .execute(Task::new("u", "nope", json!({})), None)
        .await
        .unwrap_err();
    // TS #37 以降: 未知の action は capability 名そのものとして探し、無ければ capability 名入りのエラー
    assert_eq!(
        e.to_string(),
        r#"No subagent registered with capability "nope" for action: nope"#
    );
    assert!(
        o.execute(Vec::<Task>::new(), Some(ExecutionPattern::Sequential))
            .await
            .is_err()
    );
    // 自由記述は execute アクション → 対応 Subagent なし
    assert!(o.execute("調べて", None).await.is_err());
}

#[tokio::test]
async fn progress_events_are_forwarded() {
    let dir = tempfile::tempdir().unwrap();
    let o = orchestrator(dir.path());
    let mut rx = o.subscribe();
    o.execute(Task::new("e1", "document", json!({ "content": "x" })), None)
        .await
        .unwrap();
    let mut progress = vec![];
    let mut statuses = vec![];
    while let Ok(ev) = rx.try_recv() {
        match ev {
            SubagentEvent::Progress { agent_id, report } => {
                assert_eq!(agent_id, "document-001");
                assert_eq!(report.task_id, "e1");
                progress.push(report.progress);
            }
            SubagentEvent::StatusChanged { status, .. } => statuses.push(status),
        }
    }
    assert_eq!(progress, vec![0.2, 0.5, 0.7, 0.9]);
    assert_eq!(statuses, vec![AgentStatus::Running, AgentStatus::Completed]);
}

/// 1 タスク実行後に `rx` に届いたイベント数
async fn count_events_after_one_task(
    o: &Orchestrator,
    rx: &mut tokio::sync::broadcast::Receiver<SubagentEvent>,
) -> usize {
    o.execute(Task::new("e1", "document", json!({ "content": "x" })), None)
        .await
        .unwrap();
    let mut n = 0;
    while rx.try_recv().is_ok() {
        n += 1;
    }
    n
}

#[tokio::test]
async fn reregistering_same_subagent_does_not_duplicate_events() {
    // take566/subagent#108: 同じ Arc を 2 回登録しても listener は 1 つ
    let dir = tempfile::tempdir().unwrap();
    let agent = || -> Arc<dyn Subagent> {
        Arc::new(DocumentAgent::with_options(
            DocumentAgent::default_config(),
            Some(dir.path().to_path_buf()),
        ))
    };

    let mut once = Orchestrator::new();
    once.register_subagent(agent());
    let mut rx_once = once.subscribe();
    let expected = count_events_after_one_task(&once, &mut rx_once).await;
    assert_eq!(expected, 6, "progress 4 回 + status_changed 2 回");

    let mut twice = Orchestrator::new();
    let a = agent();
    twice.register_subagent(a.clone());
    twice.register_subagent(a);
    let mut rx_twice = twice.subscribe();
    assert_eq!(
        count_events_after_one_task(&twice, &mut rx_twice).await,
        expected
    );
}

#[tokio::test]
async fn reregistering_different_instance_with_same_id_stops_forwarding_old_events() {
    // take566/subagent#114: 同じ id の別インスタンスで置き換えたら古い方のイベントは転送しない
    let dir = tempfile::tempdir().unwrap();
    let agent = || -> Arc<dyn Subagent> {
        Arc::new(DocumentAgent::with_options(
            DocumentAgent::default_config(),
            Some(dir.path().to_path_buf()),
        ))
    };
    let task = || Task::new("e1", "document", json!({ "content": "x" }));

    let mut o = Orchestrator::new();
    let old = agent();
    let new = agent();
    o.register_subagent(old.clone());
    o.register_subagent(new.clone());
    let mut rx = o.subscribe();

    old.execute(task()).await.unwrap();
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));

    new.execute(task()).await.unwrap();
    let mut n = 0;
    while rx.try_recv().is_ok() {
        n += 1;
    }
    assert_eq!(n, 6, "progress 4 回 + status_changed 2 回");
}

#[tokio::test]
async fn subagent_registered_in_two_orchestrators_forwards_to_both() {
    // 別 channel の Orchestrator にはそれぞれ転送される
    let dir = tempfile::tempdir().unwrap();
    let a: Arc<dyn Subagent> = Arc::new(DocumentAgent::with_options(
        DocumentAgent::default_config(),
        Some(dir.path().to_path_buf()),
    ));
    let mut o1 = Orchestrator::new();
    let mut o2 = Orchestrator::new();
    o1.register_subagent(a.clone());
    o2.register_subagent(a);
    let mut rx1 = o1.subscribe();
    let mut rx2 = o2.subscribe();
    let n1 = count_events_after_one_task(&o1, &mut rx1).await;
    assert_eq!(n1, 6);
    // o1 経由の実行でも o2 の購読者に同じ数だけ届く
    let mut n2 = 0;
    while rx2.try_recv().is_ok() {
        n2 += 1;
    }
    assert_eq!(n2, 6);
}

#[tokio::test]
async fn failed_task_is_recorded_in_history() {
    let agent = DocumentAgent::new();
    assert!(
        agent
            .execute(Task::new("f", "document", json!({})))
            .await
            .is_err()
    );
    let s = agent.get_state();
    assert_eq!(s.status, AgentStatus::Failed);
    assert_eq!(s.context.history.len(), 1);
    let err = s.context.history[0].error.as_ref().unwrap();
    assert_eq!(err.code, "DOCUMENT_ERROR");
    assert_eq!(s.metrics.success_rate, 0.0);
}

/// lint は allowlist にある program だけを shell なしで実行する
fn review_with_lint(dir: &std::path::Path, programs: &[&str]) -> ReviewAgent {
    use subagent::sandbox::{CommandPolicy, Sandbox, Workspace};
    ReviewAgent::with_sandbox(
        ReviewAgent::default_config(),
        Arc::new(Sandbox::new(
            Workspace::new(vec![dir.to_path_buf()]).unwrap(),
            CommandPolicy::allow(programs),
        )),
    )
}

#[cfg(windows)]
const LINT_ECHO: (&str, &str) = ("cmd", "cmd /c echo 1 error here");
#[cfg(not(windows))]
const LINT_ECHO: (&str, &str) = ("echo", "echo 1 error here");

#[tokio::test]
async fn review_runs_lint_command_when_given() {
    let dir = tempfile::tempdir().unwrap();
    let agent = review_with_lint(dir.path(), &[LINT_ECHO.0]);
    let r = agent
        .execute(Task::new(
            "l",
            "review",
            // 1 行で先頭が `/` だと絶対パス扱いで拒否されるので、コメントは行末に置く
            json!({ "source_code": "x // c", "lint_command": LINT_ECHO.1 }),
        ))
        .await
        .unwrap();
    let res = r.result.unwrap();
    assert_eq!(res["issues"][0]["type"], "error");
    assert_eq!(res["score"], 90);
}

/// allowlist に無い lint は実行せず（warn を出して）lint 無しで続ける
#[tokio::test]
async fn review_skips_lint_that_is_not_allowed() {
    let dir = tempfile::tempdir().unwrap();
    for agent in [
        review_with_lint(dir.path(), &[]),
        review_with_lint(dir.path(), &["cargo"]),
    ] {
        let r = agent
            .execute(Task::new(
                "l",
                "review",
                json!({ "source_code": "x // c", "lint_command": LINT_ECHO.1 }),
            ))
            .await
            .unwrap();
        let res = r.result.unwrap();
        assert_eq!(res["issues"], json!([]), "{res}");
        assert_eq!(res["score"], 100);
    }
}

/// review は workspace 内の source_path だけを読み、絶対パスの source_code は読まない
#[tokio::test]
async fn review_reads_only_workspace_files() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.rs"), "// c\nfn a() {}\n").unwrap();
    let secret = outside.path().join("s.rs");
    std::fs::write(&secret, "secret").unwrap();
    let agent = review_with_lint(dir.path(), &[]);
    let r = agent
        .execute(Task::new("r", "review", json!({ "source_path": "a.rs" })))
        .await
        .unwrap();
    assert_eq!(r.metrics.unwrap().tools_called, Some(1));
    for params in [
        json!({ "source_code": secret.to_string_lossy() }),
        json!({ "source_path": secret.to_string_lossy() }),
        json!({ "source_path": "../s.rs" }),
    ] {
        let e = agent
            .execute(Task::new("r", "review", params.clone()))
            .await
            .unwrap_err();
        assert_eq!(e.name(), "SandboxError", "{params}: {e}");
    }
}

#[tokio::test]
async fn a2a_task_request_roundtrip() {
    use subagent::{A2AProtocol, MessageType, TaskRequestPayload};
    let dir = tempfile::tempdir().unwrap();
    let o = orchestrator(dir.path());
    let req = A2AProtocol::create_task_request(
        "client",
        "orchestrator",
        &TaskRequestPayload {
            task_id: "a1".into(),
            action: "research".into(),
            parameters: json!({ "query": "q" }).as_object().cloned().unwrap(),
            context: None,
        },
        None,
        Some("corr".into()),
    );
    let resp = o.handle_a2a_message(&req).await.unwrap();
    assert_eq!(resp.message_type, Some(MessageType::TaskResult));
    assert_eq!(resp.in_reply_to.as_deref(), Some(req.message_id.as_str()));
    assert_eq!(resp.status, Some(TaskStatus::Completed));
    assert_eq!(resp.payload.unwrap()["task_id"], Value::from("a1"));

    let hb = A2AProtocol::create_heartbeat("client", "orchestrator");
    assert!(o.handle_a2a_message(&hb).await.is_none());

    let mut bad = req.clone();
    bad.to.clear();
    let e = o.handle_a2a_message(&bad).await.unwrap();
    assert_eq!(e.message_type, Some(MessageType::Error));
}

// ---------------------------------------------------------------------------
// テスト用エージェント: 受け取った context を結果として返す / 終わらない
// ---------------------------------------------------------------------------

mod probe {
    use async_trait::async_trait;
    use serde_json::{Value, json};
    use subagent::utils::ErrorHandler;
    use subagent::utils::Logger;
    use subagent::{
        AgentBase, BehaviorConfig, InterfaceConfig, Result, RoleConfig, Subagent, SubagentConfig,
        Task, TaskResult,
    };

    pub struct Probe {
        id: String,
        base: AgentBase,
        handler: ErrorHandler,
        hang: bool,
    }

    impl Probe {
        /// capability は id と同名を 1 つ持つ（TS #37 以降、未知の action は capability 名として探す）
        pub fn new(id: &str, hang: bool) -> Self {
            Self::with_capabilities(id, &[id], hang)
        }

        pub fn with_capabilities(id: &str, capabilities: &[&str], hang: bool) -> Self {
            let config = SubagentConfig {
                id: id.into(),
                name: id.into(),
                version: "0".into(),
                role: RoleConfig {
                    description: String::new(),
                    capabilities: capabilities.iter().map(|c| c.to_string()).collect(),
                    constraints: None,
                },
                interface: InterfaceConfig {
                    input: vec![],
                    output: vec![],
                },
                tools: vec![],
                behavior: BehaviorConfig::default(),
            };
            Probe {
                id: id.into(),
                base: AgentBase::new(config, vec![]),
                handler: ErrorHandler::new(Default::default(), Logger::new("probe")),
                hang,
            }
        }
    }

    #[async_trait]
    impl Subagent for Probe {
        fn base(&self) -> &AgentBase {
            &self.base
        }

        async fn execute(&self, task: Task) -> Result<TaskResult> {
            let hang = self.hang;
            let agent = self.id.clone();
            self.base
                .run_task(&task, &self.handler, "PROBE_ERROR", || async {
                    if hang {
                        std::future::pending::<()>().await;
                    }
                    let ctx = serde_json::to_value(&task.context).unwrap_or(Value::Null);
                    Ok((
                        json!({ "seen_context": ctx, "id": task.id, "agent": agent }),
                        1.0,
                        0,
                    ))
                })
                .await
        }
    }
}

#[tokio::test]
async fn sequential_previous_results_content() {
    let mut o = Orchestrator::new();
    o.register_subagent(Arc::new(probe::Probe::new("echo", false)));
    let r = o
        .execute(
            vec![
                Task::new("a", "echo", json!({})),
                with_parent(Task::new("b", "echo", json!({})), "a"),
            ],
            Some(ExecutionPattern::Sequential),
        )
        .await
        .unwrap();
    let seen = &r.results[1].result.as_ref().unwrap()["seen_context"];
    assert_eq!(seen["parent_task"], "a");
    let prev = seen["previous_results"].as_array().unwrap();
    assert_eq!(prev.len(), 1);
    assert_eq!(prev[0]["taskId"], "a");
    assert_eq!(prev[0]["result"]["id"], "a");
    // 1件目には依存がないので previous_results は無い
    assert!(r.results[0].result.as_ref().unwrap()["seen_context"].is_null());
}

#[tokio::test]
async fn hierarchical_children_see_parent_result() {
    let mut o = Orchestrator::new();
    o.register_subagent(Arc::new(probe::Probe::new("echo", false)));
    let r = o
        .execute(
            vec![
                Task::new("root", "echo", json!({})),
                with_parent(Task::new("kid", "echo", json!({})), "root"),
            ],
            Some(ExecutionPattern::Hierarchical),
        )
        .await
        .unwrap();
    let seen = &r.results[1].result.as_ref().unwrap()["seen_context"];
    assert_eq!(seen["parent_result"]["id"], "root");
}

#[tokio::test]
async fn cancelled_task_resets_agent_state() {
    let agent = Arc::new(probe::Probe::new("hang", true));
    let t = tokio::time::timeout(
        std::time::Duration::from_millis(50),
        agent.execute(Task::new("h", "hang", json!({}))),
    )
    .await;
    assert!(t.is_err(), "should time out");
    let s = agent.get_state();
    assert_eq!(s.status, AgentStatus::Idle);
    assert!(s.current_task.is_none());
}

#[tokio::test]
async fn review_requires_string_source_code() {
    let agent = ReviewAgent::new();
    for params in [
        json!({}),
        json!({ "source_code": 42 }),
        json!({ "source_code": null }),
    ] {
        let e = agent
            .execute(Task::new("r", "review", params))
            .await
            .unwrap_err();
        assert!(e.to_string().contains("source_code"), "{e}");
    }
    assert_eq!(agent.get_state().metrics.success_rate, 0.0);
}

#[tokio::test]
async fn codegen_and_document_param_types_like_ts() {
    let dir = tempfile::tempdir().unwrap();
    let cg = CodeGenAgent::with_options(CodeGenAgent::default_config(), Some(dir.path().into()));
    // language が null なら TS の既定値は効かず .js になる
    cg.execute(Task::new(
        "c",
        "codegen",
        json!({ "specification": "s", "language": null }),
    ))
    .await
    .unwrap();
    assert!(dir.path().join("generated.js").exists());

    let doc = DocumentAgent::with_options(DocumentAgent::default_config(), Some(dir.path().into()));
    assert!(
        doc.execute(Task::new(
            "d",
            "document",
            json!({ "content": "x", "format": null })
        ))
        .await
        .is_err()
    );
}

// ---------------------------------------------------------------------------
// TS src/orchestrator/orchestrator.test.ts（#37: capability ベースの選択）の移植
// ---------------------------------------------------------------------------

fn agent_of(r: &subagent::AggregatedResult) -> String {
    r.results[0].result.as_ref().unwrap()["agent"]
        .as_str()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn select_subagent_by_capability_mapped_from_action() {
    let mut o = Orchestrator::new();
    o.register_subagent(Arc::new(probe::Probe::with_capabilities(
        "a",
        &["code_generation"],
        false,
    )));
    o.register_subagent(Arc::new(probe::Probe::with_capabilities(
        "b",
        &["web_search"],
        false,
    )));
    let r = o
        .execute(Task::new("t", "research", json!({})), None)
        .await
        .unwrap();
    assert_eq!(agent_of(&r), "b");
}

#[tokio::test]
async fn select_subagent_errors_with_capability_name() {
    let mut o = Orchestrator::new();
    o.register_subagent(Arc::new(probe::Probe::with_capabilities(
        "a",
        &["code_generation"],
        false,
    )));
    let e = o
        .execute(Task::new("t", "review", json!({})), None)
        .await
        .unwrap_err();
    assert!(
        e.to_string()
            .contains(r#"No subagent registered with capability "code_analysis""#),
        "{e}"
    );
}

#[tokio::test]
async fn select_subagent_prefers_first_registered_and_keeps_slot_on_reregister() {
    // TS は Map の挿入順で最初に見つかったものを返す。同じ id を登録し直しても位置は変わらない。
    let mut o = Orchestrator::new();
    for id in ["z", "y", "x"] {
        o.register_subagent(Arc::new(probe::Probe::with_capabilities(
            id,
            &["web_search"],
            false,
        )));
    }
    for _ in 0..5 {
        let r = o
            .execute(Task::new("t", "research", json!({})), None)
            .await
            .unwrap();
        assert_eq!(agent_of(&r), "z");
    }
    // z を capability 無しで登録し直す → 位置はそのままで中身が置き換わり、y が選ばれる
    o.register_subagent(Arc::new(probe::Probe::with_capabilities("z", &[], false)));
    let r = o
        .execute(Task::new("t", "research", json!({})), None)
        .await
        .unwrap();
    assert_eq!(agent_of(&r), "y");
    assert!(o.get_subagent("z").is_some());
}

#[tokio::test]
async fn select_subagent_ignores_agent_id() {
    // 旧実装は action → 固定 id（research-001 等）で引いていた。id ではなく capability で選ぶ。
    let mut o = Orchestrator::new();
    o.register_subagent(Arc::new(probe::Probe::with_capabilities(
        "research-001",
        &["code_generation"],
        false,
    )));
    o.register_subagent(Arc::new(probe::Probe::with_capabilities(
        "other",
        &["web_search"],
        false,
    )));
    let r = o
        .execute(Task::new("t", "research", json!({})), None)
        .await
        .unwrap();
    assert_eq!(agent_of(&r), "other");
}

#[tokio::test]
/// planner は依存の深さ 1（子 → 親）しか作らず、execute_hierarchical は親を先頭に積むので、
/// execute() 経由ではネストは起きない（TS も同じ）。ここでは parent_task_id と子の並びだけを見る。
async fn hierarchical_execute_reports_parent_task_id() {
    let mut o = Orchestrator::new();
    o.register_subagent(Arc::new(probe::Probe::new("echo", false)));
    let r = o
        .execute(
            vec![
                Task::new("root", "echo", json!({})),
                with_parent(Task::new("k1", "echo", json!({})), "root"),
                with_parent(Task::new("k2", "echo", json!({})), "root"),
            ],
            Some(ExecutionPattern::Hierarchical),
        )
        .await
        .unwrap();
    assert_eq!(r.aggregated["parent_task_id"], "root");
    assert_eq!(r.aggregated["parent"]["id"], "root");
    let kids: Vec<_> = r.aggregated["children"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["task_id"].as_str().unwrap())
        .collect();
    assert_eq!(kids, vec!["k1", "k2"]);
}

/// 書き込み件数の上限はタスクごと（長く動く MCP server が上限で止まらない）
#[tokio::test]
async fn file_limit_is_counted_per_task() {
    use subagent::sandbox::{CommandPolicy, Sandbox, Workspace, WorkspaceLimits};
    let sandbox_with = |dir: &std::path::Path, max_files: usize| {
        Arc::new(Sandbox::new(
            Workspace::with_limits(
                vec![dir.to_path_buf()],
                WorkspaceLimits {
                    max_files,
                    ..Default::default()
                },
            )
            .unwrap(),
            CommandPolicy::disabled(),
        ))
    };
    let dir = tempfile::tempdir().unwrap();
    // 1 タスクで 2 ファイル（本体とテスト）を書く。上限 2 なら、別の名前で何回やっても通る
    let cg =
        CodeGenAgent::with_sandbox(CodeGenAgent::default_config(), sandbox_with(dir.path(), 2));
    for lang in ["typescript", "javascript", "typescript"] {
        cg.execute(Task::new(
            "c",
            "codegen",
            json!({ "specification": "s", "language": lang }),
        ))
        .await
        .unwrap();
    }
    assert!(dir.path().join("generated.js.test.js").exists());
    // 上限 1 なら 1 タスクの中で超えるので失敗
    let dir = tempfile::tempdir().unwrap();
    let cg =
        CodeGenAgent::with_sandbox(CodeGenAgent::default_config(), sandbox_with(dir.path(), 1));
    let e = cg
        .execute(Task::new("c", "codegen", json!({ "specification": "s" })))
        .await
        .unwrap_err();
    assert_eq!(e.name(), "SandboxError", "{e}");
}

/// create_default_orchestrator の 4 エージェントは typed tool を持ち、LLM は Unconfigured。
/// typed tool は mock の出力を返さずに NotConfigured になる（`execute` は従来どおり）
#[tokio::test]
async fn default_orchestrator_agents_have_typed_tools_without_llm() {
    use subagent::core::CallCtx;
    use subagent::llm::LlmError;
    let o = subagent::create_default_orchestrator();
    for (id, tool, args) in [
        ("research-001", "research", json!({ "query": "q" })),
        ("codegen-001", "codegen", json!({ "task": "t" })),
        ("review-001", "review", json!({ "code": "fn a() {}" })),
        ("document-001", "document", json!({ "content": "c" })),
    ] {
        let agent = o.get_subagent(id).unwrap();
        let t = agent.typed_tool().unwrap();
        assert_eq!(t.name, tool);
        assert_eq!(t.input_schema["additionalProperties"], json!(false), "{id}");
        assert!(t.input_schema["required"].is_array(), "{id}");
        // behavior.timeout は既定で無い（deadline は SUBAGENT_DEADLINE_SECS だけ）
        assert_eq!(agent.get_config().behavior.timeout, None, "{id}");
        let ctx = CallCtx::with_deadline(
            tokio::time::Instant::now() + std::time::Duration::from_secs(60),
        );
        let e = agent.call_typed(args, ctx).await.unwrap_err();
        assert!(
            matches!(e, subagent::Error::Llm(LlmError::NotConfigured)),
            "{id}: {e:?}"
        );
    }
}
