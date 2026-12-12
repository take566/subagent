# Changelog

## [Unreleased]

### 破壊的変更
- `llm::client_from_env` / `llm::shared_from_env` は agent id（`&str`、usage file 名に使う）を引数に取る。`run_stdio` は `AGENT_ID` を反映した後の id を渡す
- `LlmConfig` に `state_dir`（`Option<PathBuf>`）と `usage_id`（`String`、既定 `default`）を足した

### 1 日の token 上限の永続化
- `SUBAGENT_STATE_DIR` を設定すると、`SUBAGENT_MAX_TOKENS_PER_DAY` の使用量（使用量 + 送信中の予約）を `<dir>/usage-<agent id>-<UTC 日付>` に保存し、再起動や同じ agent id の別 process と共有する。読み書きは排他 lock（Unix は flock、Windows は LockFileEx。std の `File::lock`）の中で行い、tmp に書いてから rename で置き換える。日付が変わると新しい file で 0 から数える。未設定なら従来どおり process ごと
- state を読めない・書けない時（dir を作れない、中身が数字でない、I/O エラー）は送らずにエラーにする（fail closed）。精算で書けない時は予約した見積もりを数えたまま stderr に出す。精算の前に落ちた process の見積もりも数えたまま残る
- `SUBAGENT_STATE_DIR` がある時、agent id が ASCII の英数字・`-`・`_` 以外を含むか空なら起動しない（exit code 2）
- 古い日付の file は消さない。web_search / web_fetch の server tool の使用量は数えない（別 issue）

### sandbox
- `run_command` の timeout で、直接の子だけでなく孫プロセス（`cargo` → `rustc`、`npm` → `node` など）も止める。Unix は子を新しい process group で起動して group に SIGKILL を送り、Windows は子を `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` の Job Object に入れて job ごと終了させる。timeout しなかった時に残ったプロセスは従来どおり止めない。README の既知の限界から該当の項目を消した

### 修正
- 同じエージェントで複数タスクが並行して動くと、ツール呼び出しのログ（`Calling tool: ...` / `Tool ... completed` / `Tool ... failed`）に別タスクの `task_id` / `correlation_id` が載ることがあった。`run_task` の中ではタスクごとの task-local から取るようにした。`run_task` の外（`invoke_tool` など）では従来どおり `current_task` の値を使う（#69）

## [3.0.0] - 2026-11-29

`file_create` の結果の path を workspace からの相対パスにした破壊的変更を含む release。

### 破壊的変更
- `file_create` の結果の `path` は、workspace の最初の root（`SUBAGENT_ROOTS` の先頭、または `with_options` の `base_dir`）からの相対パスで、区切りは `/`（`./a//b`、`a\b` は `a/b`）。以前は「設定どおりの root + 相対パス」の絶対パスで、Windows では `C:/ws\d\n.md` のように区切りが混ざり、sandbox が絶対パスを拒否するので次のツールの入力に使えなかった。同じ値を使う codegen の `execute` の `files[].path` / `test_files[].path` と document の `execute` の `document_path`（Orchestrator の結果にも載る）も相対パスになる。fs の path として使う場合は root と join すること
- `Workspace::display_path` を `Workspace::relative_path`（`String` を返す）に置き換えた

### bin の引数
- `--help` / `-h`（それだけを渡した時）は usage を stdout に出して exit 0。以前は不明な引数と同じく stderr に出して exit 2 だった。usage は `Usage: <bin> [--version | --help]`

### CI・release
- release.yml は PR で paths の絞り込みをやめ、毎回走る。新しい job `release-ready`（check / build / verify / assemble が全部 success の時だけ成功。`if: always()`）を master の必須チェックにする。assemble を直接必須にしないのは、前の job が失敗すると assemble が skipped になり、必須チェックでは skipped が成功と数えられるため
- `v*` の tag を ruleset で守る: 作成は repository の admin だけ、上書きと削除は admin も不可（ruleset を無効にしない限り）

### ドキュメント
- README の attestation の確かめ方に `--signer-workflow` と `--source-ref` を足した（tag から release.yml が build したものだけを受け入れる）

### deadline の修正
- typed tool（`CallCtx::deadline`）には server の deadline より `min(2 秒, 全体の 1/10)` 早い deadline を渡す。以前は同じ時刻だったので、agent が deadline で止まって途中の結果（codegen の書いたファイルの一覧など）をまとめる前に server の timer が切れ、`Error: Deadline exceeded ...` だけが返ることがあった
- Claude API の送信の枠（`max_concurrency`）の待ちも deadline に含める。以前は残り時間を枠を待つ前に計算したので、枠の待ちの分だけ deadline を過ぎて request が走った。枠を待つ間に deadline を過ぎたら送らずに `DeadlineExceeded`（予約も課金もしない）
- `McpEnv::deadline` のコメントを実装に合わせた（不正な値は既定値にならず設定エラー）

## [2.0.0] - 2026-11-29

Phase 1〜3（エージェントを Claude につなぐ）と Phase 4（release binary）をまとめた最初の release。

### 破壊的変更（概要）
- MCP server の既定は `SUBAGENT_MCP_MODE=hermes`: 各 server は typed tool（`research` / `codegen` / `review` / `document`）を 1 つだけ公開する。従来の direct tool と `execute` は `SUBAGENT_MCP_MODE=full` の時だけ
- typed tool は LLM（Claude、`SUBAGENT_ANTHROPIC_API_KEY`）で動く。鍵が無ければ mock の結果を返さずに `LLM is not configured` の isError
- ファイル操作とコマンドは sandbox（`SUBAGENT_ROOTS`、`SUBAGENT_CODEGEN_ALLOWED_COMMANDS`）に閉じ込めた。shell は使わない
- bin の引数: `--version` は `<bin> <version>` を出して exit 0。それ以外の引数は usage を stderr に出して exit 2（server は起動しない。以前は引数を無視して起動した）
- initialize の `serverInfo.version` は Cargo の package.version（以前は `1.0.0` 固定）

### Phase 4（release binary）
- `.github/workflows/release.yml`: `v<major>.<minor>.<patch>` の tag で Linux x86_64（glibc）/ macOS arm64 / Windows x86_64 の binary を作り、別 job で smoke test してから GitHub Release に `hermes-subagent-<agent>-<target>[.exe]`（12 個）と `SHA256SUMS`、`THIRD-PARTY-LICENSES.html` を載せる。build provenance の attestation 付き。PR と `workflow_dispatch` では build・検査と、載せるものを揃える（`assemble`）ところまで。公開の前に tag が build した commit を指していることを確かめる
- `[profile.release]`: `lto = "thin"`、`codegen-units = 1`、`strip = true`。Windows は CRT を静的リンクする（VC++ 再頒布パッケージが要らない）
- `tests/release_smoke.rs`: bin（または `SUBAGENT_RELEASE_BIN_DIR` の release asset）を起動し、serverInfo、hermes の tools/list、ダミーの鍵で起動しても外へ通信しないこと、typed tool の呼び出しが proxy の env に従って Claude API への `CONNECT` を test の proxy に送ること（proxy は 403 を返して中継しない）、feature 無しの `replay` で exit 2（読める fixture を渡しても feature が無いという理由で拒む）、`--version`、不明な引数で exit 2、stdin を閉じると終わることを確かめる
- `LICENSE`（MIT）を追加した。cargo-about の設定（`about.toml` / `about.hbs`）
- cargo-deny の対象に `aarch64-apple-darwin` を足した

### Phase 3e（codegen の typed tool）
- `codegen` の typed tool は Claude が text editor tool（`str_replace_based_edit_tool`: view / create / str_replace / insert）で workspace にコードを書く。変更したファイルは呼び出しごとに `{path, kind: created|modified}` で返す（並行呼び出しで混ざらない）
- deadline と cancel の後は書かない（Workspace の lock の中で確かめる）。`.git` への書き込みは拒否する。途中結果は `Error::Incomplete` で structuredContent に載せ、エラー文字列とログには要約だけを出す
- `files` 入力は nonce 付きの untrusted ブロックで渡し、上限を設ける。1 応答の tool_result は合計 20 万文字まで。`allow_commands` はまだ無効

### Phase 3d（research の typed tool）
- `research` の typed tool は Claude が `web_search` / `web_fetch`（server tool、`max_uses`・`max_content_tokens`・`allowed_domains`）で調べる。結果は `summary` / `sources` / `citations` / `search_errors` / `grounded` / `partial`
- 応答には untrusted の印（`untrusted_notice`）と後続のエージェント向けの plain text を付け、`cited_text` は返さない。出典を得た後の失敗は `partial` で返す
- runner は送信前に予算を見積もって確かめる（全エージェント）

### Phase 3c（review の typed tool）
- `review` の typed tool は Claude が structured output でレビューする。入力は `code` か workspace 内の `path` のどちらか一方（上限 12 万文字、予算 15 万 token、`max_tokens` 32000）。issue の `type` は error / warning / info
- コードと lint の出力は nonce 付きの untrusted ブロックで渡す。lint の起動失敗は `lint_error` で返す

### Phase 3b（document の typed tool）
- `document` の typed tool は LLM（Claude）が文書を書く（`mode: "llm"`、既定）。`mode: "verbatim"` は LLM 無しで従来どおり保存する。出力は workspace の `docs/generated-<timestamp>-<8 桁の hex>.<ext>`（並行呼び出しでも上書きしない）。結果は `{path, format, mode, title, bytes, tokens_used, stop_reason}`。`content` は llm で 60000 文字まで
- **挙動の変更**: verbatim の `html` は `content` の `&` `<` `>` を escape してから `<pre>` で包む（3a の仮実装・`execute` は escape しない）
- 書き込みが IO エラーで失敗したら作りかけのファイルを消す

### Phase 3a（エージェントを LLM につなぐ土台）
- MCP の `SUBAGENT_MCP_MODE`: 既定の `hermes` は各 server の typed tool（`research` / `codegen` / `review` / `document`）だけを公開し、direct tool と `execute` の呼び出しを拒否する。`full` 以外の値は `hermes`（fail closed）。**既定の挙動の変更**: 従来のツールを使うには `SUBAGENT_MCP_MODE=full`
- typed tool（inputSchema は `additionalProperties: false` と `required`。server 側でも検証して `Error: Invalid arguments: ...`）。今は引数を既存の `execute` に写す仮実装で、LLM が未設定なら mock の結果を返さずに `LLM is not configured` の isError
- `SUBAGENT_DEADLINE_SECS`（既定 540）: request を受けた時から数えて tools/call を打ち切る（同時実行数の待ちを含む）。1〜86400 の整数でなければ起動しない（exit code 2）。client の `notifications/cancelled` でも打ち切る（取り消した request には応答も進捗も送らない）。エージェントの `behavior.timeout` は既定で無くなり（以前は 30〜120 秒、使われていなかった）、設定した時だけ deadline を縮める
- `notifications/progress`: `_meta.progressToken` 付きの request に開始・runner の往復ごと・終了を送る（1 ずつ増える。終了は応答の前、応答の後は送らない。開始・終了の通知は 2 秒で諦める）
- `Subagent::typed_tool` / `Subagent::call_typed` と `core::CallCtx`（deadline / `ProgressSink` / `CancellationToken`）、`core::ProgressNotifier`
- `llm::RunObserver` と `ConversationRunner::with_observer`（往復ごとに呼ぶ）
- `llm::AgentLlmSettings`（model / max_tokens / effort / token_budget / max_iterations / cache。エージェントごとの既定と `SUBAGENT_[<AGENT>_]MODEL` / `_EFFORT` / `_TOKEN_BUDGET`）、`llm::AgentLlm`、`llm::AgentKind`
- 各エージェントの `with_llm(client, settings)`（`new()` などの既定は `UnconfiguredLlm`）。`ReviewAgent::with_lint_command`（bin は `SUBAGENT_REVIEW_LINT_COMMAND`）
- bin は `llm::client_from_env` で client を 1 つ作る。`SUBAGENT_LLM_BACKEND`（空 / `anthropic` / `replay`）、`replay` は feature `replay` 付きの build だけで `SUBAGENT_LLM_REPLAY_FILE` を読む。不明な値・feature なしの `replay`・不正な effort / 予算では起動しない（exit code 2）
- `SUBAGENT_MAX_TOKENS_PER_DAY` は server process ごとの上限（4 server は別々に数える）であることを README に明記
- `mcp::run_stdio` は `AgentKind` と `|config, client, settings|` の build を取る（signature の変更）
- `execute` の既定の task id は `task-<uuid>`（以前は `task-<ミリ秒>`）
- `bash_tool`（CodeGen）の説明を「許可された program を shell を通さずに実行する ...」に直した（shell は使っていない）
- test: TS 版の golden を `tests/golden/ts/` に移し、`full` で比べる。Rust 版の golden（`tests/golden/rust/`、`GOLDEN_BLESS=1`）を追加。golden の子プロセスは API 鍵と `SUBAGENT_*` / `ANTHROPIC_*` を外し、proxy を `127.0.0.1:9` に向ける
- 依存: `tokio-util`（`CancellationToken`。rmcp が既に使っている版）、dev の tokio に `test-util`（paused time）

### 挙動の変更（MCP の使い勝手）
- Research エージェントの `execute`（`SUBAGENT_MCP_MODE=full` / Orchestrator の経路）は `query` が無い・空（空白だけを含む）・文字列でないとき ``Invalid parameter: `query` (non-empty string) is required`` で失敗する（検索は呼ばない）。以前は TS 版どおり「「undefined」に関する調査結果」（数値なら「「42」…」）で completed になっていた。Orchestrator 経由では、このタスクの失敗が実行全体のエラーになる。直接呼ぶ `web_search` ツールは変えていない
- `execute`（`full`）の inputSchema に `required: ["action"]` と、`action` / `task_id` の `minLength: 1` を書いた（検証の内容は変えていない）

### ドキュメント
- `mcp-config.example.json` の codegen / review / document に `env.SUBAGENT_ROOTS` を入れた。以前の例のままではファイルを扱うツールがすべてエラーになった

### Phase 2（sandbox）

#### 追加
- `sandbox` モジュール（`Workspace` / `run_command` / `Sandbox`）。ファイル操作を `SUBAGENT_ROOTS` の中に閉じ込め、コマンドを allowlist の program だけに絞る
  - `Workspace::resolve` は絶対パス・`..`・`C:`・`\\?\` / UNC・`:`（代替データストリーム）・Windows の予約名（拡張子付きも）・末尾のドット / 空白を拒否し、最寄りの既存祖先を canonicalize して root の中か確かめる。open 後に handle の実パス（Windows `GetFinalPathNameByHandleW`、Linux `/proc/self/fd`、macOS `F_GETPATH`）も確かめる
  - text editor 向けの操作 `view`（行番号付き）/ `create` / `str_replace`（ちょうど 1 回だけ一致したときに置換）/ `insert`、作成・変更したファイルの追跡（`changes()`）、サイズ（`SUBAGENT_MAX_FILE_BYTES`、既定 1 MiB）と件数（`SUBAGENT_MAX_FILES`、既定 200）の上限
  - `run_command` は既定で無効。`SUBAGENT_CODEGEN_ALLOWED_COMMANDS` の bare な program 名だけを shell なしで実行し、cwd は workspace、stdin は null、timeout（`SUBAGENT_COMMAND_TIMEOUT_SECS`、既定 120 秒）で kill、出力は 3 万文字で切る。子の env は `PATH`（相対 entry は除く）/ `HOME` / `USERPROFILE` / `TEMP` / `TMP` / `TMPDIR` / `SystemRoot` だけ
- `Error::Sandbox`（`name()` は `SandboxError`）
- `CodeGenAgent::with_sandbox` / `default_tools_in`、`ReviewAgent::with_sandbox` / `default_tools_in`
- Review の `source_path` パラメータ（workspace 内の相対パスのファイルを読む）
#### 挙動の変更（sandbox）
- `file_create` / `str_replace` / `view` は `SUBAGENT_ROOTS`（または `with_options` の `base_dir`）の中の相対パスだけを扱う。roots が無ければエラー（`SUBAGENT_ROOTS is not set ...`）を返し、カレントディレクトリには書かない。絶対パスや `..` はエラー。ツール名と引数の定義は変えていない
- `file_create` の結果の `path` は「設定どおりの root + 相対パス」
- `bash_tool`（CodeGen）と Review の lint（`bash_tool` / `lint_command`）は shell を通さなくなった（`cmd /d /s /c` / `/bin/sh -c` を廃止）。`SUBAGENT_CODEGEN_ALLOWED_COMMANDS` が無ければエラー。引用符の外の shell の構文（`|` `&&` `;` `>` `$(...)` など）はエラー。`cwd` は workspace 内の相対パス。時間切れなら `timed_out: true`、出力を切ったら `truncated: true` が付く。program を起動できなければツールのエラーになる（以前は `success: false`）
- Review は絶対パスの `source_code` を読まなくなった（1 行で `/` 始まりか絶対パスならエラー）。ファイルは `source_path` で workspace 内の相対パスを渡す。複数行の `source_code` は `//` で始まってもコードとして扱う。`source_code` の interface 定義は `required: false` になった（`source_path` とどちらか）
- lint が allowlist に無いなどで実行できないときは、これまでどおり warn を出して lint 無しで続ける
- `FileCreateTool::new` / `StrReplaceTool::new` は `Arc<Sandbox>` を取る。`ViewTool` / `BashTool` / `LintTool` は `Default` をやめて `new(Arc<Sandbox>)` になった。`tools::run_shell` / `ShellOutput` / `resolve_path` は削除した
- `CodeGenAgent::new()` / `DocumentAgent::new()` / `create_default_orchestrator()` は `SUBAGENT_ROOTS` を workspace にする（未設定ならファイルを作るタスクは失敗する）。`with_options(.., Some(dir))` は `dir` を root にする（無ければ作る）
- テスト: golden の MCP サーバーは作業ディレクトリを `SUBAGENT_ROOTS` にして起動する（golden の記録は変えていない）
#### sandbox の追加修正（PR #77 の review）
- 通常ファイル以外（FIFO など）は開かずに拒否する。以前は Linux で FIFO を open すると lock を握ったまま止まった。最後の component は link を辿らずに開く（Unix `O_NOFOLLOW | O_NONBLOCK`、Windows `FILE_FLAG_OPEN_REPARSE_POINT`）
- `SUBAGENT_MAX_FILES` はタスクごとの上限になった（`Workspace::begin_task`。エージェントの `run_task` と MCP の direct tool の呼び出しごとに数え直す）。以前は process 全体で数えたので、長く動く MCP server は 200 件で書けなくなった。`changes()` も今のタスクの分だけを返す。`Tool` trait に既定で何もしない `begin_task` を追加した
- 無いディレクトリは 1 段ずつ作り、作るたびに root の中か確かめる（`create_dir_all` をやめた）
- エラーメッセージに root の外の実パスを載せない（渡された相対パスだけ）
- `resolve_dir`（コマンドの `cwd`）は `.` と空文字を root として受け付ける
- Review: `// TODO` のような `/` で始まる 1 行のコードを、パスとして拒否しなくなった（パスらしい値だけを拒否する）
- Windows: allowlist と program の名前に `.exe` 以外の拡張子（`.bat` / `.cmd`）を使えない
- 子に渡す `PATH` から workspace の中を指す entry を除く。Windows 向けに `APPDATA` / `LOCALAPPDATA` / `ProgramData` / `SystemDrive` / `PATHEXT` / `ComSpec` も渡す
- 読み出しもリンク数 2 以上のファイルを拒否する（書き込みと同じ）
- CI に `macos-latest` を追加した（macOS の `F_GETPATH` の実装をコンパイルする）
- 既知の限界（README に記載）: 競合時に root の外に空のファイル / ディレクトリができうる（中身は書かない）、`changes()` は別名（8.3・大文字小文字）を別々に載せる、コマンドはファイル操作と直列化しない、timeout で kill するのは直接の子だけ

### Phase 1（LLM の土台）
- `llm` モジュール: Claude Messages API の型、`LlmClient` trait と偽 client、`AnthropicClient`（retry、token の上限、`SUBAGENT_MAX_TOKENS_PER_DAY` の 1 日上限）、tool 実行の往復を回す `ConversationRunner`（部分結果を返す）

## [1.1.0] - 2026-11-28

### 変更
- 実装を TypeScript から Rust に移植（tokio / serde / rmcp）。TypeScript 版（src/*.ts, package.json など）は削除
- MCP サーバーは `target/release/*-server` のバイナリになった（`mcp-config.example.json` を更新）

### 修正
- ログを stdout ではなく stderr に出力するようにした（TS 版は MCP の stdio を汚していた）
- 並列実行で1つが失敗しても、他のタスクを最後まで実行してから最初のエラーを返すようにした。キャンセル時もエージェントの状態を戻す
- 進捗イベントを、エージェントの「現在のタスク」ではなく実行中のタスク ID に紐づけた（並列実行時の取り違えを防ぐ）
- シェル実行（`bash_tool`）で stdin を null にした（MCP サーバーの入力を子プロセスが読まないように）
- sequential で結果が空のとき、例外ではなくエラーを返すようにした

### 挙動の変更
- Review エージェントは `npm run lint` を固定で実行しなくなった。`lint_command` パラメータを指定したときだけ lint を実行する。`metrics.tools_called` は実際に呼んだツール数になった
- Review エージェントは Windows の絶対パス（`C:\...`）もファイルパスとして扱う
- CodeGen / Document エージェントに出力先ディレクトリ（`with_options` の `base_dir`）を追加した
- `str_replace` の `search` はリテラル文字列、`replace` も `$1` `$&` などを解釈しないそのままの文字列として扱う（TS #53 と同じ）。一致が 0 件ならファイルを書き戻さず `replaced: false` を返す。JS の置換規則を再現していた公開関数 `tools::js_replace_all` は削除した
- Review の lint 出力は ESLint stylish / tsc / flake8・ruff を言語別に解釈し、`file` `line` `column` `rule` `tool` `language` 付きの指摘にする（TS #41 と同じ）。TS との違い:
  - 行末の `\r` は落としてから解釈する（CRLF の出力も読める）
  - stdout に加えて stderr も解釈する（TS は stdout のみ）
- Document エージェントに Notion の `notion_page_create` / `notion_page_update` ツールを追加した（TS #45 と同じ。`NOTION_TOKEN` は呼び出し時に読む）。TS との違い:
  - 2000 文字ごとの分割で、サロゲートペア（絵文字など）を途中で切らない（TS は UTF-16 単位でそのまま切る）
  - 文字列でないパラメータは `InvalidParameter` エラーにする。`null` は未指定扱いで、`content: null` は空文字列として扱う（TS は `split` で例外）
  - 引数エラーのメッセージには `Invalid parameter: ` が前に付く（例: `Invalid parameter: page_id is required`）
  - ページ作成後の本文追記が失敗したら、エラーに作成済みの page_id を含める
  - HTTP は接続 10 秒・全体 60 秒でタイムアウトする
- 各エージェントに `default_tools` / `with_tools` を追加した（ツールを差し替えて作れる）
- エラー情報の `stack` は出力しない（`details.name` にエラー種別を入れる）。ファイル操作のエラーにはパスを含める
- 必要な Rust は 1.89 以降

### 挙動の変更（master の TS 修正 #38 / #40 / #44 / #54 の移植）
- `A2AProtocol::serialize` は `Result<String, String>` を返す。不正なメッセージは `Invalid A2A message: ...` のエラー
- `A2AProtocol::deserialize` のエラー型は `serde_json::Error` から `String` になった（`Invalid A2A message: malformed JSON` など）。`validate_value(&Value)` / `is_message` を追加
- `A2AProtocol::validate_message` は TS #38 と同じ厳密な検証（必須 key の型、timestamp、type、response の status、metadata、type ごとの payload）をする。`Orchestrator::handle_a2a_message` もこれを通るので、以前は受け付けていたメッセージ（payload 不正、timestamp 不正など）がエラー応答になる
- timestamp は ISO 8601 系（RFC 3339、タイムゾーン無しの日時、日付のみ。日付と時刻の区切りは `T` か空白）だけを有効とし、うるう秒（`:60`）は無効。JS の `Date.parse` が実装依存で受けるその他の書式（`2024/01/01`、RFC 2822 など）は受け付けない
- `mcp::run_stdio` の引数は `(default_config, build, label)` になった（`AGENT_ID` を反映した config からエージェントを作るため）
- MCP サーバーは `AGENT_ID`（agent id の上書き）と `MAX_CONCURRENT`（tools/call の同時実行数の上限）を読む
- MCP の `execute` は引数を agent に渡す前に検証する（TS #54）。`action` が空でない文字列でない、`task_id` が空でない文字列でない（数値も不可）、`parameters` が object でない場合は `Error: Invalid arguments: ...` の isError を返す
- `Logger::child` / `LogFields` を追加し、Subagent のツール呼び出し・進捗のログに `task_id` / `correlation_id` / `status` / `duration` を載せる
- Orchestrator のタスク実行ログを TS #44 に揃えた。`Executing task: <id>`（`status: "started"`）、`Task finished: <id>`（結果の `status` と `duration`）、`Task failed: <id>`（ERROR、`status: "failed"`、`duration`、`data.error`）に、そのタスクの `task_id` / `correlation_id` を載せる（correlation_id の無いタスクには載らない）
- `RetryManager` は `max_attempts = 0` のとき関数を呼ばずに `Retry failed` を返す（以前は 1 回呼んでいた。TS と同じ）

### 既知の制限
- `validate_value` / `is_message` は TS と同じ範囲しか見ないので、検証は通っても Rust の構造体に合わず `deserialize` だけ失敗するメッセージがある（例: task_request の `status: "bogus"`、`metadata.priority: "bogus"`）

## [1.0.0] - 2025-12-30

### 追加
- Subagentシステムの基本実装
- Research Agent実装
- CodeGen Agent実装
- Review Agent実装
- Document Agent実装
- Orchestrator実装（Task Parser, Planner, Result Aggregator）
- A2A通信プロトコル実装
- エラーハンドリングとリトライ機構
- ログ・監視システム
- MCP統合
- 使用例とドキュメント

### 機能
- Sequential, Parallel, Hierarchical, Conditional実行パターン
- タスクの依存関係管理
- 結果の集約と統合
- プログレスレポート
- メトリクス収集

