//! 실제 데이터 수집 시험: Claude 훅과 Codex 기록 감시를 DB까지 거쳐 확인한다.

mod common;

use ai_task_notifier::clock::Clock;
use ai_task_notifier::collect::{self, CodexWatcher};
use ai_task_notifier::model::{EventKind, SessionState};
use common::*;
use std::io::Write;

fn hook(ev: &str, extra: serde_json::Value) -> String {
    let mut v = serde_json::json!({"session_id": "sess-aaaa-bbbb-cccc", "cwd": "/Users/x/work/my-app", "hook_event_name": ev});
    if let (Some(o), Some(e)) = (v.as_object_mut(), extra.as_object()) {
        o.extend(e.clone());
    }
    v.to_string()
}

#[tokio::test]
async fn claude_hooks_drive_session_state() {
    let h = harness().await;
    let svc = &h.svc;
    let sid = "sess-aaaa-bbbb-cccc";
    // 훅을 켜기 전에 시작한 세션: 처음 본 것이 도구 완료여도 폴더 이름 제목으로 진행 중 등록
    collect::run_claude_hook(
        svc,
        &hook("PostToolUse", serde_json::json!({"tool_name": "Bash"})),
    )
    .await
    .unwrap();
    let b = svc
        .session_brief(collect::CLAUDE, sid)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (b.state, b.title.as_str()),
        (SessionState::Running, "my-app")
    );
    // 이미 진행 중이면 도구 완료는 쓰지 않는다(10분 안)
    let v = svc.snapshot_version().await.unwrap();
    collect::run_claude_hook(
        svc,
        &hook("PostToolUse", serde_json::json!({"tool_name": "Read"})),
    )
    .await
    .unwrap();
    assert_eq!(svc.snapshot_version().await.unwrap(), v);
    // 질문 → 입력 대기, 도구 완료 → 해제
    collect::run_claude_hook(
        svc,
        &hook(
            "PreToolUse",
            serde_json::json!({"tool_name": "AskUserQuestion"}),
        ),
    )
    .await
    .unwrap();
    assert_eq!(h.counts().await.0, 0);
    collect::run_claude_hook(
        svc,
        &hook(
            "PostToolUse",
            serde_json::json!({"tool_name": "AskUserQuestion"}),
        ),
    )
    .await
    .unwrap();
    assert_eq!(h.counts().await.0, 1);
    // Esc로 멈춤(Stop 없음) → idle_prompt 알림으로 유휴
    collect::run_claude_hook(
        svc,
        &hook(
            "Notification",
            serde_json::json!({"notification_type": "idle_prompt"}),
        ),
    )
    .await
    .unwrap();
    assert_eq!(h.counts().await.0, 0);
    // 종료 후 재개(SessionStart)하면 되살아남
    collect::run_claude_hook(svc, &hook("SessionEnd", serde_json::json!({})))
        .await
        .unwrap();
    assert!(h.svc.snapshot().await.unwrap().sessions.is_empty());
    collect::run_claude_hook(
        svc,
        &hook("SessionStart", serde_json::json!({"source": "resume"})),
    )
    .await
    .unwrap();
    assert_eq!(h.svc.snapshot().await.unwrap().sessions.len(), 1);
    // 잘못된 입력은 오류(호출한 쪽이 삼킴), 세션 ID 없는 입력은 무시
    assert!(collect::run_claude_hook(svc, "not json").await.is_err());
    collect::run_claude_hook(svc, r#"{"hook_event_name":"Stop"}"#)
        .await
        .unwrap();
}

#[tokio::test]
async fn placeholder_title_is_replaced_by_folder_name() {
    let h = harness().await;
    let sid = "sess-aaaa-bbbb-cccc";
    // 제목 없이 먼저 생긴 세션(제목 = ID 앞 12자)
    h.send(ev(
        collect::CLAUDE,
        sid,
        ai_task_notifier::model::EventKind::TurnEnded,
    ))
    .await;
    assert_eq!(
        h.svc
            .session_brief(collect::CLAUDE, sid)
            .await
            .unwrap()
            .unwrap()
            .title,
        "sess-aaaa-bb"
    );
    collect::run_claude_hook(&h.svc, &hook("UserPromptSubmit", serde_json::json!({})))
        .await
        .unwrap();
    assert_eq!(
        h.svc
            .session_brief(collect::CLAUDE, sid)
            .await
            .unwrap()
            .unwrap()
            .title,
        "my-app"
    );
}

fn line(v: serde_json::Value) -> String {
    format!("{v}\n")
}

#[tokio::test]
async fn codex_watcher_reads_new_lines_once() {
    let h = harness().await;
    let home = tempfile::tempdir().unwrap();
    let day = home.path().join("sessions/2026/11/26");
    std::fs::create_dir_all(&day).unwrap();
    let f = day.join("rollout-2026-11-26T10-00-00-abc.jsonl");
    let mut file = std::fs::File::create(&f).unwrap();
    write!(file, "{}", line(serde_json::json!({"type": "session_meta", "payload": {"id": "cx-1", "cwd": "/w/api-tests"}}))).unwrap();
    write!(
        file,
        "{}",
        line(serde_json::json!({"type": "event_msg", "payload": {"type": "task_started"}}))
    )
    .unwrap();
    // 깨진 글자·대화 내용 줄은 멈추지 않고 건너뛴다
    file.write_all(b"{\"type\":\"response_item\",\"payload\":{\"text\":\"\xff\xfe\"}}\n")
        .unwrap();
    write!(file, "{}", line(serde_json::json!({"timestamp": "2026-11-26T01:00:00Z", "type": "event_msg", "payload": {"type": "token_count",
        "rate_limits": {"primary": {"used_percent": 35.0, "window_minutes": 300, "resets_at": 1_900_000_000},
                        "secondary": {"used_percent": 20.0, "window_minutes": 10080, "resets_at": 1_900_100_000}}}}))).unwrap();
    drop(file);

    let mut w = CodexWatcher::new(home.path());
    w.poll(&h.svc).await.unwrap();
    let snap = h.svc.snapshot().await.unwrap();
    assert_eq!(snap.running, 1);
    assert_eq!(snap.sessions[0].title, "api-tests");
    let u: Vec<_> = snap
        .usage
        .iter()
        .map(|u| (u.window.as_str(), u.used_percent))
        .collect();
    assert_eq!(u, vec![("five_hour", 35.0), ("seven_day", 20.0)]);
    assert_eq!(
        snap.usage[0].observed_at.to_rfc3339(),
        "2026-11-26T01:00:00+00:00",
        "관측 시각은 기록 시각"
    );

    // 이어 쓴 줄만 반영(쓰는 중인 마지막 줄은 다음에)
    let mut file = std::fs::OpenOptions::new().append(true).open(&f).unwrap();
    write!(file, "{}", line(serde_json::json!({"type": "event_msg", "payload": {"type": "task_complete", "last_agent_message": "비밀"}}))).unwrap();
    write!(file, "{{\"type\":\"event_msg\"").unwrap();
    drop(file);
    w.poll(&h.svc).await.unwrap();
    assert_eq!(h.counts().await.0, 0, "작업 완료 → 유휴");

    // 서버를 다시 켜도(새 감시자) 같은 줄을 두 번 반영하지 않는다
    let v = h.svc.snapshot_version().await.unwrap();
    let mut w2 = CodexWatcher::new(home.path());
    w2.poll(&h.svc).await.unwrap();
    assert_eq!(h.svc.snapshot_version().await.unwrap(), v);
    let dump: String = sqlx::query_scalar("SELECT group_concat(title) FROM sessions")
        .fetch_one(h.svc.pool())
        .await
        .unwrap();
    assert!(!dump.contains("비밀"), "대화 내용은 저장하지 않음");
}

#[tokio::test]
async fn codex_fresh_user_turn_clears_other_awaiting_but_replays_and_subthreads_do_not() {
    let h = harness().await;
    let now = |off: i64| {
        chrono::DateTime::from_timestamp_millis(h.clock.now_ms() + off)
            .unwrap()
            .to_rfc3339()
    };
    h.start(collect::CLAUDE, "other").await;
    h.send(ev(collect::CLAUDE, "other", EventKind::TurnEnded)).await;
    h.clock.advance(1000);
    let home = tempfile::tempdir().unwrap();
    let day = home.path().join("sessions/2026/12/03");
    std::fs::create_dir_all(&day).unwrap();
    // 늦게 읽은(오래된) 턴 시작: 새 지시로 보지 않는다
    let f = day.join("rollout-2026-12-03T10-00-00-main.jsonl");
    let mut file = std::fs::File::create(&f).unwrap();
    write!(file, "{}", line(serde_json::json!({"type": "session_meta", "payload": {"id": "cx-main", "cwd": "/w/main", "thread_source": "user"}}))).unwrap();
    write!(file, "{}", line(serde_json::json!({"timestamp": now(-10 * 60_000), "type": "event_msg", "payload": {"type": "task_started"}}))).unwrap();
    drop(file);
    // Codex가 만든 검토 스레드: 상위의 활동일 뿐 따로 세션을 세우지 않는다
    let g = day.join("rollout-2026-12-03T10-00-01-guard.jsonl");
    let mut file = std::fs::File::create(&g).unwrap();
    write!(file, "{}", line(serde_json::json!({"type": "session_meta", "payload": {"id": "cx-guard", "cwd": "/w/main",
        "thread_source": "guardian_review", "source": {"subagent": {"other": "guardian"}}, "parent_thread_id": "cx-main"}}))).unwrap();
    write!(file, "{}", line(serde_json::json!({"timestamp": now(0), "type": "event_msg", "payload": {"type": "task_started"}}))).unwrap();
    write!(file, "{}", line(serde_json::json!({"timestamp": now(0), "type": "event_msg", "payload": {"type": "task_complete"}}))).unwrap();
    drop(file);
    let mut w = CodexWatcher::new(home.path());
    w.poll(&h.svc).await.unwrap();
    let other = || async {
        h.svc
            .session_brief(collect::CLAUDE, "other")
            .await
            .unwrap()
            .unwrap()
            .state
    };
    assert_eq!(other().await, SessionState::AwaitingInput);
    assert!(h.svc.session_brief(collect::CODEX, "cx-guard").await.unwrap().is_none());
    let main = h.svc.session_brief(collect::CODEX, "cx-main").await.unwrap().unwrap();
    assert_eq!((main.state, main.title.as_str()), (SessionState::Running, "main"));
    // 방금 쓴 턴 시작 = 새 지시 → 다른 세션의 지시 대기 정리
    let mut file = std::fs::OpenOptions::new().append(true).open(&f).unwrap();
    write!(file, "{}", line(serde_json::json!({"timestamp": now(-1000), "type": "event_msg", "payload": {"type": "task_complete"}}))).unwrap();
    write!(file, "{}", line(serde_json::json!({"timestamp": now(0), "type": "event_msg", "payload": {"type": "task_started"}}))).unwrap();
    drop(file);
    w.poll(&h.svc).await.unwrap();
    assert_eq!(other().await, SessionState::Completed);
}

#[tokio::test]
async fn session_title_follows_transcript_custom_title() {
    let h = harness().await;
    let dir = tempfile::tempdir().unwrap();
    let t = dir.path().join("s.jsonl");
    // 앞부분에 옛 이름, 끝부분에 바뀐 이름. 사이를 64KB 넘게 채워 끝부분만 읽는지 확인
    let mut body = String::from("{\"type\":\"custom-title\",\"customTitle\":\"옛 이름\"}\n");
    body.push_str(&format!("{{\"type\":\"user\",\"x\":\"{}\"}}\n", "a".repeat(70_000)));
    body.push_str("{\"type\":\"custom-title\",\"customTitle\":\"P0b 4~6단계\"}\n{\"type\":\"assistant\"}\n");
    std::fs::write(&t, body).unwrap();
    assert_eq!(collect::transcript_title(&t).as_deref(), Some("P0b 4~6단계"));
    let tp = t.to_str().unwrap();
    // 폴더 이름(my-app)이 아니라 기록의 제목으로 등록
    collect::run_claude_hook(&h.svc, &hook("SessionStart", serde_json::json!({"transcript_path": tp})))
        .await
        .unwrap();
    let b = h.svc.session_brief(collect::CLAUDE, "sess-aaaa-bbbb-cccc").await.unwrap().unwrap();
    assert_eq!(b.title, "P0b 4~6단계");
    // 앱에서 이름을 바꾸면 다음 프롬프트 때 따라간다
    std::fs::write(&t, "{\"type\":\"custom-title\",\"customTitle\":\"새 이름\"}\n").unwrap();
    collect::run_claude_hook(&h.svc, &hook("UserPromptSubmit", serde_json::json!({"transcript_path": tp})))
        .await
        .unwrap();
    let b = h.svc.session_brief(collect::CLAUDE, "sess-aaaa-bbbb-cccc").await.unwrap().unwrap();
    assert_eq!(b.title, "새 이름");
    // 제목 기록이 없으면 폴더 이름
    assert_eq!(collect::transcript_title(&dir.path().join("없음.jsonl")), None);
}

fn ag_hook(ev: &str, extra: serde_json::Value) -> String {
    let mut v = serde_json::json!({
        "conversationId": "ec33ebf9-0cba-4100-8142-c61503f6c587",
        "cwd": "/Users/x/work/ignored",
        "workspacePaths": ["/Users/x/work/gem-app"],
        "hookEventName": ev,
        "modelName": "gemini-test",
    });
    if let (Some(o), Some(e)) = (v.as_object_mut(), extra.as_object()) {
        o.extend(e.clone());
    }
    v.to_string()
}

#[tokio::test]
async fn antigravity_hooks_drive_session_state() {
    let h = harness().await;
    let svc = &h.svc;
    let sid = "ec33ebf9-0cba-4100-8142-c61503f6c587";
    let state = || async {
        let b = svc
            .session_brief(collect::ANTIGRAVITY, sid)
            .await
            .unwrap()
            .unwrap();
        (b.state, b.title)
    };
    // 대화 시작 → 작업 공간 폴더 이름으로 유휴 등록
    collect::run_antigravity_hook(svc, &ag_hook("SessionStart", serde_json::json!({})))
        .await
        .unwrap();
    assert_eq!(state().await, (SessionState::Idle, "gem-app".to_string()));
    // 모델 호출 → 진행 중. 프롬프트는 저장하지 않는다
    collect::run_antigravity_hook(
        svc,
        &ag_hook("PreInvocation", serde_json::json!({"invocationNum": 1, "lastUserInput": "비밀 프롬프트"})),
    )
    .await
    .unwrap();
    assert_eq!(state().await.0, SessionState::Running);
    // 같은 턴의 다음 호출은 DB에 쓰지 않는다(이벤트 기록도 늘지 않음)
    let keys = event_key_count(svc).await;
    collect::run_antigravity_hook(
        svc,
        &ag_hook("PreInvocation", serde_json::json!({"invocationNum": 2})),
    )
    .await
    .unwrap();
    assert_eq!(event_key_count(svc).await, keys);
    // 10분이 지나면 관측 시각만 갱신한다(오래 도는 작업이 정리에 걸리지 않게)
    let before = svc.session_brief(collect::ANTIGRAVITY, sid).await.unwrap().unwrap().updated_at;
    h.clock.advance(11 * 60_000);
    collect::run_antigravity_hook(
        svc,
        &ag_hook("PreInvocation", serde_json::json!({"invocationNum": 3})),
    )
    .await
    .unwrap();
    let b = svc.session_brief(collect::ANTIGRAVITY, sid).await.unwrap().unwrap();
    assert_eq!((b.state, b.updated_at), (SessionState::Running, before + 11 * 60_000));
    // 남은 작업이 있는 멈춤은 계속 진행 중
    collect::run_antigravity_hook(
        svc,
        &ag_hook("Stop", serde_json::json!({"terminationReason": "NO_TOOL_CALL", "fullyIdle": false})),
    )
    .await
    .unwrap();
    assert_eq!(state().await.0, SessionState::Running);
    // 완전히 멈춤 → 지시 대기
    collect::run_antigravity_hook(
        svc,
        &ag_hook("Stop", serde_json::json!({"terminationReason": "NO_TOOL_CALL", "fullyIdle": true})),
    )
    .await
    .unwrap();
    assert_eq!(state().await.0, SessionState::AwaitingInput);
    // 지시 대기 뒤의 fullyIdle=false Stop만으로는 진행 중으로 되살리지 않는다
    collect::run_antigravity_hook(
        svc,
        &ag_hook("Stop", serde_json::json!({"fullyIdle": false})),
    )
    .await
    .unwrap();
    assert_eq!(state().await.0, SessionState::AwaitingInput);
    // 다른 이벤트·ID 없는 입력은 무시(이벤트 기록도 늘지 않음)
    let keys = event_key_count(svc).await;
    collect::run_antigravity_hook(svc, &ag_hook("PostToolUse", serde_json::json!({})))
        .await
        .unwrap();
    collect::run_antigravity_hook(svc, r#"{"hookEventName":"Stop"}"#)
        .await
        .unwrap();
    collect::run_antigravity_hook(svc, &ag_hook("PreToolUse", serde_json::json!({})))
        .await
        .unwrap();
    assert_eq!(event_key_count(svc).await, keys);
    // 프롬프트 내용이 DB의 어느 표에도 남지 않는다
    let tables: Vec<String> =
        sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table'")
            .fetch_all(svc.pool())
            .await
            .unwrap();
    for t in tables {
        use sqlx::Row;
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!("SELECT * FROM \"{t}\"")))
            .fetch_all(svc.pool())
            .await
            .unwrap();
        for r in rows {
            for i in 0..r.len() {
                let text = r.try_get::<Option<String>, _>(i).ok().flatten().unwrap_or_default();
                assert!(!text.contains("비밀"), "{t}에 프롬프트가 남음");
            }
        }
    }
}

async fn event_key_count(svc: &ai_task_notifier::service::Service) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM event_keys")
        .fetch_one(svc.pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn antigravity_hook_registers_unseen_conversation_running() {
    let h = harness().await;
    let svc = &h.svc;
    // 훅을 켜기 전에 시작한 대화: 처음 본 것이 모델 호출이어도 폴더 이름으로 진행 중 등록
    collect::run_antigravity_hook(
        svc,
        &ag_hook("PreInvocation", serde_json::json!({"workspacePaths": [], "cwd": "/Users/x/work/from-cwd"})),
    )
    .await
    .unwrap();
    let b = svc
        .session_brief(collect::ANTIGRAVITY, "ec33ebf9-0cba-4100-8142-c61503f6c587")
        .await
        .unwrap()
        .unwrap();
    assert_eq!((b.state, b.title.as_str()), (SessionState::Running, "from-cwd"));
}

#[tokio::test]
async fn antigravity_new_turn_clears_other_awaiting_sessions() {
    let h = harness().await;
    let svc = &h.svc;
    // 다른 세션(Claude)이 턴을 마쳐 지시 대기
    h.start("claude-code", "other").await;
    h.send(ev("claude-code", "other", EventKind::TurnEnded)).await;
    h.clock.advance(1000);
    // Gemini에서 새 턴(PreInvocation) → 사용자의 새 지시로 보고 정리
    collect::run_antigravity_hook(svc, &ag_hook("PreInvocation", serde_json::json!({})))
        .await
        .unwrap();
    let b = svc.session_brief("claude-code", "other").await.unwrap().unwrap();
    assert_eq!(b.state, SessionState::Completed);
    // 같은 턴 안의 다음 모델 호출은 새 지시가 아니다
    h.start("claude-code", "other2").await;
    h.send(ev("claude-code", "other2", EventKind::TurnEnded)).await;
    h.clock.advance(1000);
    collect::run_antigravity_hook(svc, &ag_hook("PreInvocation", serde_json::json!({})))
        .await
        .unwrap();
    let b = svc.session_brief("claude-code", "other2").await.unwrap().unwrap();
    assert_eq!(b.state, SessionState::AwaitingInput);
}

/// Antigravity 앱 데이터 폴더 모양을 흉내 낸다: <app>/brain/<id>, <app>/conversation_summaries.db
async fn fake_app_dir(sid: &str, title: Option<&str>) -> tempfile::TempDir {
    use sqlx::{ConnectOptions, Connection};
    let app = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(app.path().join("brain").join(sid)).unwrap();
    let mut c = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(app.path().join("conversation_summaries.db"))
        .create_if_missing(true)
        .connect()
        .await
        .unwrap();
    sqlx::query("CREATE TABLE conversation_summaries (conversation_id text PRIMARY KEY, title text NOT NULL DEFAULT '', preview text NOT NULL DEFAULT '')")
        .execute(&mut c)
        .await
        .unwrap();
    if let Some(t) = title {
        sqlx::query("INSERT INTO conversation_summaries VALUES (?, ?, '대화 미리보기')")
            .bind(sid)
            .bind(t)
            .execute(&mut c)
            .await
            .unwrap();
    }
    c.close().await.unwrap();
    app
}

#[tokio::test]
async fn antigravity_uses_app_conversation_title() {
    let h = harness().await;
    let svc = &h.svc;
    let sid = "ec33ebf9-0cba-4100-8142-c61503f6c587";
    let app = fake_app_dir(sid, None).await;
    let dir = app.path().join("brain").join(sid);
    // 프로젝트 밖 대화: 폴더도 앱 제목도 없으면 ID 조각
    let no_ws = serde_json::json!({"workspacePaths": [], "cwd": "", "artifactDirectoryPath": dir});
    collect::run_antigravity_hook(svc, &ag_hook("SessionStart", no_ws.clone()))
        .await
        .unwrap();
    let title = || async {
        svc.session_brief(collect::ANTIGRAVITY, sid).await.unwrap().unwrap().title
    };
    assert_eq!(title().await, "ec33ebf9-0cb");
    // 첫 턴 뒤 앱이 제목을 붙이면 멈춤 때 따라간다(미리보기는 읽지 않음)
    drop(app);
    let app = fake_app_dir(sid, Some("Korean Greeting")).await;
    let dir = app.path().join("brain").join(sid);
    collect::run_antigravity_hook(svc, &ag_hook("PreInvocation", no_ws.clone()))
        .await
        .unwrap();
    let with_dir = serde_json::json!({"workspacePaths": [], "cwd": "", "artifactDirectoryPath": dir, "fullyIdle": true});
    collect::run_antigravity_hook(svc, &ag_hook("Stop", with_dir))
        .await
        .unwrap();
    assert_eq!(title().await, "Korean Greeting");
    let b = svc.session_brief(collect::ANTIGRAVITY, sid).await.unwrap().unwrap();
    assert_eq!(b.state, SessionState::AwaitingInput);
    // 대화 ID와 폴더가 맞지 않으면 읽지 않는다
    let other = serde_json::json!({"artifactDirectoryPath": app.path().join("brain").join("other")});
    assert_eq!(
        collect::antigravity_app_title(&serde_json::from_str(&ag_hook("Stop", other)).unwrap(), sid).await,
        None
    );
    // transcriptPath로도 찾는다
    let tp = serde_json::json!({"transcriptPath": dir.join(".system_generated/logs/transcript.jsonl")});
    assert_eq!(
        collect::antigravity_app_title(&serde_json::from_str(&ag_hook("Stop", tp)).unwrap(), sid).await.as_deref(),
        Some("Korean Greeting")
    );
}
