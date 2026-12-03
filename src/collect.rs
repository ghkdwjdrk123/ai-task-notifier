//! 실제 제공자 상태 수집.
//!
//! - Claude Code 세션: Claude Code 훅 입력(JSON)을 이벤트로 바꾼다(`notifier hook claude`).
//! - Claude 사용량: `claude -p /usage` 출력(모델 호출 없음)을 읽는다.
//! - Codex 세션·사용량: `~/.codex/sessions/**/rollout-*.jsonl`에 새로 붙는 줄을 읽는다.
//! - Antigravity(Gemini) 세션: Antigravity 훅 입력(JSON)을 이벤트로 바꾼다(`notifier hook antigravity`).
//! - Gemini 사용량: 폰의 새로고침 때만 `agy -p /usage` 출력(모델 호출 없음)을 읽는다.
//!
//! 대화 내용(프롬프트·답변)은 읽거나 저장하지 않는다. 세션 제목은 작업 폴더 이름만 쓴다.

use crate::model::{EventKind, ProviderEvent, SessionOutcome, SessionState, UsageWindow};
use crate::service::Service;
use anyhow::{Context, Result};
use chrono::{DateTime, Datelike, Local, NaiveDate, NaiveTime, TimeZone};
use serde_json::Value;
use std::collections::HashMap;
use std::io::{BufRead, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub const CLAUDE: &str = "claude-code";
pub const CODEX: &str = "codex";
/// Google Antigravity(Gemini) 앱·CLI. 폰에는 "Gemini"로 보인다.
pub const ANTIGRAVITY: &str = "antigravity";

/// 작업 폴더 경로 → 세션 제목(마지막 폴더 이름).
pub fn title_from_cwd(cwd: &str) -> String {
    Path::new(cwd)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "세션".into())
}

// ---------- Claude Code 훅 ----------

/// 훅 입력 하나를 어떻게 처리할지.
#[derive(Debug, Clone, PartialEq)]
pub enum HookAction {
    /// 이 이벤트들을 넣는다.
    Ingest(Vec<EventKind>),
    /// 도구 실행이 끝남: 권한·입력 대기 중이었으면 해제, 아니면 가끔 관측 시각만 갱신.
    ToolFinished,
    Ignore,
}

/// Stop 훅의 `background_tasks`에 아직 도는 백그라운드 에이전트가 있는지.
/// 셸 작업은 세지 않는다: 개발 서버·감시처럼 끝나지 않는 것이 많아, 세면 계속 '진행 중'으로 남는다.
fn has_background_agent(input: &Value) -> bool {
    input
        .get("background_tasks")
        .and_then(Value::as_array)
        .is_some_and(|tasks| {
            tasks.iter().any(|t| {
                let ty = t.get("type").and_then(Value::as_str).unwrap_or("");
                t.get("status").and_then(Value::as_str) == Some("running")
                    && !ty.is_empty()
                    && !ty.contains("shell")
                    && !ty.contains("bash")
            })
        })
}

/// 앱이 프롬프트 자리에 넣는 자동 알림의 머리말(백그라운드 작업 완료, 다른 세션 소식 등).
const CLAUDE_AUTOMATIC_PROMPTS: &[&str] = &[
    "<task-notification>",
    "<side-sessions-event>",
    "<ci-monitor-event>",
    "<system-reminder>",
];

/// `UserPromptSubmit`의 프롬프트가 앱이 넣은 자동 알림인지. 머리말만 보고, 내용은 저장하지 않는다.
fn claude_prompt_is_automatic(input: &Value) -> bool {
    input
        .get("prompt")
        .and_then(Value::as_str)
        .map(str::trim_start)
        .is_some_and(|p| CLAUDE_AUTOMATIC_PROMPTS.iter().any(|t| p.starts_with(t)))
}

/// Claude Code 훅 입력 → 할 일. `session_id`가 없으면 무시.
pub fn claude_hook_action(input: &Value) -> (Option<String>, HookAction) {
    let sid = input
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    let cwd = input.get("cwd").and_then(Value::as_str).unwrap_or("");
    let ev = input
        .get("hook_event_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let action = match ev {
        "SessionStart" => HookAction::Ingest(vec![EventKind::SessionStarted {
            title: title_from_cwd(cwd),
        }]),
        // 백그라운드 작업 완료 알림 등 앱이 넣는 프롬프트는 사용자 지시가 아니다(턴 재개만)
        "UserPromptSubmit" if claude_prompt_is_automatic(input) => {
            HookAction::Ingest(vec![EventKind::TurnStarted])
        }
        "UserPromptSubmit" => HookAction::Ingest(vec![EventKind::UserPrompt]),
        // 턴은 끝났어도 백그라운드 에이전트가 돌고 있으면 그 결과로 곧 다시 이어지므로 '진행 중'
        "Stop" if has_background_agent(input) => HookAction::Ingest(vec![EventKind::TurnStarted]),
        "Stop" | "StopFailure" => HookAction::Ingest(vec![EventKind::TurnEnded]),
        "SessionEnd" => HookAction::Ingest(vec![EventKind::SessionEnded {
            outcome: SessionOutcome::Completed,
        }]),
        // 폰 답을 기다리는 별도 경로(claude_answer::run_permission_hook)
        "PermissionRequest" => HookAction::Ignore,
        "Notification" => match input.get("notification_type").and_then(Value::as_str) {
            Some("permission_prompt") | Some("elicitation_dialog") => {
                HookAction::Ingest(vec![EventKind::PermissionRequested {
                    detail: Some("권한".into()),
                }])
            }
            // 입력을 기다림(Esc로 멈춘 경우 Stop 훅이 없어 이것으로 유휴 처리)
            Some("idle_prompt") => HookAction::Ingest(vec![EventKind::TurnEnded]),
            _ => HookAction::Ignore,
        },
        "PreToolUse"
            if input.get("tool_name").and_then(Value::as_str) == Some("AskUserQuestion") =>
        {
            HookAction::Ingest(vec![EventKind::PermissionRequested {
                detail: Some("질문".into()),
            }])
        }
        "PostToolUse" | "PostToolUseFailure" => HookAction::ToolFinished,
        _ => HookAction::Ignore,
    };
    (sid, action)
}

/// 세션 기록 파일(`transcript_path`)의 마지막 제목. 앱 사이드바·`/rename`의 이름이
/// `{"type":"custom-title","customTitle":…}` 줄로 계속 덧붙는다. 끝부분만 읽는다(64KB, 없으면 1MB).
/// 제목만 꺼내고 대화 내용은 읽어 두지 않는다.
pub fn transcript_title(path: &Path) -> Option<String> {
    if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
        return None;
    }
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    for window in [64u64 << 10, 1u64 << 20] {
        let start = len.saturating_sub(window);
        f.seek(SeekFrom::Start(start)).ok()?;
        let mut buf = Vec::new();
        std::io::Read::read_to_end(&mut std::io::Read::take(&f, window), &mut buf).ok()?;
        let text = String::from_utf8_lossy(&buf);
        // 첫 줄은 중간부터 잘렸을 수 있다(파싱 실패로 걸러짐)
        let found = text.lines().rev().filter(|l| l.contains("\"custom-title\"")).find_map(|l| {
            let v: Value = serde_json::from_str(l).ok()?;
            let t = v.get("customTitle")?.as_str()?.trim();
            (!t.is_empty()).then(|| t.chars().take(200).collect::<String>())
        });
        if found.is_some() || start == 0 {
            return found;
        }
    }
    None
}

/// 처음 보는 세션이거나 제목이 아직 ID 조각이면 제목(기록의 제목, 없으면 작업 폴더 이름)을 넣는 이벤트.
fn title_event(
    brief: &Option<crate::service::SessionBrief>,
    sid: &str,
    cwd: &str,
    want: Option<&str>,
) -> Option<EventKind> {
    let placeholder: String = sid.chars().take(12).collect();
    let needs_title = brief.as_ref().is_none_or(|b| b.title == placeholder);
    let title = want.map(str::to_string).or_else(|| (!cwd.is_empty()).then(|| title_from_cwd(cwd)))?;
    needs_title.then_some(EventKind::SessionStarted { title })
}

pub(crate) async fn title_event_if_needed(
    svc: &Service,
    sid: &str,
    cwd: &str,
    transcript: Option<&str>,
) -> Result<Option<EventKind>> {
    let brief = svc.session_brief(CLAUDE, sid).await?;
    let want = transcript.and_then(|p| transcript_title(Path::new(p)));
    Ok(title_event(&brief, sid, cwd, want.as_deref()))
}

/// `notifier hook claude`: 표준 입력의 훅 JSON 하나를 반영한다.
/// Claude Code를 방해하지 않도록 호출한 쪽에서 오류를 삼키고 항상 0으로 끝낸다.
pub async fn run_claude_hook(svc: &Service, input: &str) -> Result<()> {
    let v: Value = serde_json::from_str(input).context("훅 입력이 JSON이 아닙니다")?;
    let (Some(sid), action) = claude_hook_action(&v) else {
        return Ok(());
    };
    let cwd = v.get("cwd").and_then(Value::as_str).unwrap_or("");
    // 폰 답을 기다리던 창이 맥에서 먼저 처리됐는지 먼저 정리한다
    crate::claude_answer::close_answered_elsewhere(svc, &v).await?;
    let brief = svc.session_brief(CLAUDE, &sid).await?;
    // 앱에 보이는 세션 이름: 세션 시작·프롬프트·턴 종료 때(또는 아직 제목이 없을 때) 기록 파일에서 읽는다
    let ev_name = v.get("hook_event_name").and_then(Value::as_str).unwrap_or("");
    let placeholder: String = sid.chars().take(12).collect();
    let read_title = matches!(ev_name, "SessionStart" | "UserPromptSubmit" | "Stop" | "StopFailure")
        || brief.as_ref().is_none_or(|b| b.title == placeholder);
    let want_title = if read_title {
        v.get("transcript_path")
            .and_then(Value::as_str)
            .and_then(|p| transcript_title(Path::new(p)))
    } else {
        None
    };
    let mut kinds = match action {
        HookAction::Ignore => return Ok(()),
        HookAction::Ingest(k) => k,
        HookAction::ToolFinished => match &brief {
            // 도구 호출마다 DB에 쓰지 않도록: 대기 중이면 해제, 아니면 10분에 한 번만 관측 시각 갱신
            Some(b) if b.state == SessionState::WaitingPermission => {
                vec![EventKind::PermissionResolved]
            }
            Some(b) if svc.now() - b.updated_at > 10 * 60_000 => vec![EventKind::SubagentActivity],
            Some(_) => return Ok(()),
            // 훅을 켜기 전에 시작한 세션: 도구가 돌고 있으니 진행 중으로 등록
            None => vec![EventKind::TurnStarted],
        },
    };
    // SessionStart의 폴더 이름 대신 기록의 제목
    if let Some(t) = &want_title {
        for k in kinds.iter_mut() {
            if let EventKind::SessionStarted { title } = k {
                *title = t.clone();
            }
        }
    }
    if !matches!(kinds.first(), Some(EventKind::SessionStarted { .. }))
        && let Some(t) = title_event(&brief, &sid, cwd, want_title.as_deref())
    {
        kinds.insert(0, t);
    }
    for kind in kinds {
        let ev = ProviderEvent {
            provider: CLAUDE.into(),
            session_id: sid.clone(),
            event_id: format!("hook:{}", uuid::Uuid::new_v4().simple()),
            kind,
        };
        svc.ingest(&ev).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    }
    // 앱에서 이름을 바꿨으면 따라간다
    if let Some(t) = &want_title {
        svc.set_session_title(CLAUDE, &sid, t).await?;
    }
    Ok(())
}

// ---------- Antigravity(Gemini) 훅 ----------

/// Antigravity 훅 입력의 세션 제목(앱 제목이 없을 때): 작업 공간(첫 폴더) 이름, 없으면 cwd 폴더 이름.
/// 프롬프트(`lastUserInput`)는 읽지 않는다.
fn antigravity_title(input: &Value) -> Option<String> {
    let path = input
        .get("workspacePaths")
        .and_then(Value::as_array)
        .and_then(|a| a.iter().find_map(Value::as_str))
        .filter(|p| !p.is_empty())
        .or_else(|| input.get("cwd").and_then(Value::as_str).filter(|p| !p.is_empty()))?;
    Some(title_from_cwd(path))
}

/// Antigravity(앱·CLI 공통) 훅 입력 → 할 일. `conversationId`가 없으면 무시.
///
/// - SessionStart: 대화 등록(유휴)
/// - PreInvocation: 모델 호출 직전 = 진행 중(대화 한 턴에 여러 번 온다)
/// - Stop: 에이전트 반복이 끝남 = 지시 대기. 다만 `fullyIdle`이 false면 아직 남은 작업이 있어
///   진행 중으로 둔다(이미 진행 중일 때만, [`run_antigravity_hook`]에서 확인).
///
/// 권한 요청 전용 이벤트는 없어 '입력 대기'는 알 수 없다(앱 자체 원격 제어 알림이 맡음).
pub fn antigravity_hook_action(input: &Value) -> (Option<String>, HookAction) {
    let sid = input
        .get("conversationId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let ev = input.get("hookEventName").and_then(Value::as_str).unwrap_or("");
    let action = match ev {
        "SessionStart" => HookAction::Ingest(vec![EventKind::SessionStarted {
            title: antigravity_title(input).unwrap_or_default(),
        }]),
        "PreInvocation" => HookAction::Ingest(vec![EventKind::TurnStarted]),
        "Stop" if input.get("fullyIdle").and_then(Value::as_bool) == Some(false) => {
            HookAction::Ingest(vec![EventKind::TurnStarted])
        }
        "Stop" => HookAction::Ingest(vec![EventKind::TurnEnded]),
        _ => HookAction::Ignore,
    };
    (sid, action)
}

/// 훅 입력의 대화 폴더(`<앱 데이터>/brain/<대화 ID>`). `artifactDirectoryPath`, 없으면 `transcriptPath`에서.
/// 대화 ID와 `brain` 폴더 이름이 맞을 때만 돌려준다(엉뚱한 경로를 읽지 않게).
fn antigravity_conversation_dir(input: &Value, sid: &str) -> Option<PathBuf> {
    let expand = |p: &str| -> PathBuf {
        match (p.strip_prefix("~/"), std::env::var_os("HOME")) {
            (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
            _ => PathBuf::from(p),
        }
    };
    let dir = input
        .get("artifactDirectoryPath")
        .and_then(Value::as_str)
        .map(expand)
        .or_else(|| {
            let t = expand(input.get("transcriptPath").and_then(Value::as_str)?);
            // …/brain/<ID>/.system_generated/logs/transcript.jsonl
            t.ancestors().nth(3).map(Path::to_path_buf)
        })?;
    let ok = dir.file_name()? == sid
        && dir.parent()?.file_name()? == "brain";
    ok.then_some(dir)
}

/// Antigravity 앱에 보이는 대화 제목. 앱 데이터 폴더의 `conversation_summaries.db`에서 제목 칸만 읽는다
/// (대화 내용·미리보기는 읽지 않음). 없거나 못 읽으면 None.
pub async fn antigravity_app_title(input: &Value, sid: &str) -> Option<String> {
    use sqlx::{ConnectOptions, Connection};
    let dir = antigravity_conversation_dir(input, sid)?;
    let db = dir.parent()?.parent()?.join("conversation_summaries.db");
    if !db.is_file() {
        return None;
    }
    let opts = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&db)
        .read_only(true)
        .busy_timeout(Duration::from_millis(500));
    let read = async {
        let mut conn = opts.connect().await.ok()?;
        let t: Option<String> = sqlx::query_scalar(
            "SELECT title FROM conversation_summaries WHERE conversation_id = ?",
        )
        .bind(sid)
        .fetch_optional(&mut conn)
        .await
        .ok()?;
        let _ = conn.close().await;
        t
    };
    let t = tokio::time::timeout(Duration::from_secs(1), read).await.ok()??;
    let t = t.trim();
    (!t.is_empty()).then(|| t.chars().take(200).collect())
}

/// `notifier hook antigravity`: 표준 입력의 Antigravity 훅 JSON 하나를 반영한다.
/// 호출한 쪽에서 오류를 삼키고 표준 출력에 `{}`(아무 결정 없음)만 쓴다.
pub async fn run_antigravity_hook(svc: &Service, input: &str) -> Result<()> {
    let v: Value = serde_json::from_str(input).context("훅 입력이 JSON이 아닙니다")?;
    let (Some(sid), HookAction::Ingest(mut kinds)) = antigravity_hook_action(&v) else {
        return Ok(());
    };
    let brief = svc.session_brief(ANTIGRAVITY, &sid).await?;
    let ev_name = v.get("hookEventName").and_then(Value::as_str).unwrap_or("");
    let placeholder: String = sid.chars().take(12).collect();
    let no_title = brief.as_ref().is_none_or(|b| b.title == placeholder);
    // 앱에 보이는 제목: 대화 시작·멈춤 때(앱이 첫 턴 뒤 제목을 붙임), 또는 아직 제목이 없을 때 읽는다
    let want_title = if matches!(ev_name, "SessionStart" | "Stop") || no_title {
        antigravity_app_title(&v, &sid).await
    } else {
        None
    };
    // 남은 작업이 있는 Stop(fullyIdle=false)은 이미 진행 중일 때만 진행 중을 이어 간다
    // (지시 대기로 내려간 대화를 이것만으로 되살리면 뒤따르는 Stop이 없을 때 진행 중에 묶인다)
    if ev_name == "Stop"
        && matches!(kinds.as_slice(), [EventKind::TurnStarted])
        && brief.as_ref().is_none_or(|b| b.state != SessionState::Running)
    {
        kinds.clear();
    }
    // PreInvocation은 턴 안에서 모델을 부를 때마다 온다: 이미 진행 중이면 쓰지 않고,
    // 10분이 지났으면 관측 시각만 갱신한다(오래 도는 작업이 3시간 정리에 걸려 유휴로 내려가지 않게)
    if matches!(kinds.as_slice(), [EventKind::TurnStarted])
        && let Some(b) = &brief
        && b.state == SessionState::Running
    {
        if svc.now() - b.updated_at <= 10 * 60_000 {
            kinds.clear();
        } else {
            kinds = vec![EventKind::SubagentActivity];
        }
    }
    // 여기까지 남은 PreInvocation = 쉬던 대화의 새 턴 = 사용자의 새 지시
    if ev_name == "PreInvocation" && matches!(kinds.as_slice(), [EventKind::TurnStarted]) {
        kinds = vec![EventKind::UserPrompt];
    }
    // 대화 시작의 폴더 이름 대신 앱의 제목
    if let Some(t) = &want_title {
        for k in kinds.iter_mut() {
            if let EventKind::SessionStarted { title } = k {
                *title = t.clone();
            }
        }
    }
    // 처음 보는 대화(훅을 켜기 전에 시작했거나 SessionStart를 놓침): 앱 제목(없으면 폴더 이름)으로 먼저 등록
    if !kinds.is_empty()
        && !matches!(kinds.first(), Some(EventKind::SessionStarted { .. }))
        && no_title
        && let Some(title) = want_title.clone().or_else(|| antigravity_title(&v))
    {
        kinds.insert(0, EventKind::SessionStarted { title });
    }
    for kind in kinds {
        let ev = ProviderEvent {
            provider: ANTIGRAVITY.into(),
            session_id: sid.clone(),
            event_id: format!("hook:{}", uuid::Uuid::new_v4().simple()),
            kind,
        };
        svc.ingest(&ev).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    }
    // 앱에서 제목이 생기거나 바뀌면 따라간다(관측 시각은 그대로)
    if let Some(t) = &want_title {
        svc.set_session_title(ANTIGRAVITY, &sid, t).await?;
    }
    Ok(())
}

// ---------- Claude 사용량(/usage 출력) ----------

/// `/usage` 출력 줄에서 사용량 창을 뽑는다.
/// 예: "Current session: 21% used · resets Nov 26 at 7:49am (Asia/Seoul)"
///     "Current week (all models): 42% used · resets Dec 1 at 8:59pm (Asia/Seoul)"
/// 초기화 시각은 이 맥의 현지 시간대로 해석한다(CLI가 현지 시간대로 출력).
pub fn parse_claude_usage(text: &str, now: DateTime<Local>) -> Vec<UsageWindow> {
    let mut out = Vec::new();
    for line in text.lines().map(str::trim) {
        let Some(rest) = line.strip_prefix("Current ") else {
            continue;
        };
        let Some((label, after)) = rest.split_once(':') else {
            continue;
        };
        let name = window_name(label.trim());
        let Some(name) = name else { continue };
        let after = after.trim();
        let Some(pct_end) = after.find('%') else {
            continue;
        };
        let raw = after[..pct_end].trim();
        // "<1% used" 같은 값은 0으로
        let Ok(pct) = raw
            .trim_start_matches('<')
            .trim()
            .parse::<f64>()
            .map(|v| if raw.starts_with('<') { 0.0 } else { v })
        else {
            continue;
        };
        if !(0.0..=100.0).contains(&pct) {
            continue;
        }
        // 출력의 시간대(괄호)가 이 맥의 시간대와 다르면 초기화 시각을 비운다(틀린 시각보다 없는 게 낫다)
        let resets_at = after.split_once("resets ").and_then(|(_, r)| {
            let (when, zone) = match r.split_once(" (") {
                Some((w, z)) => (w.trim(), Some(z.trim_end_matches(')').trim())),
                None => (r.trim(), None),
            };
            if let (Some(z), Some(local)) = (zone, local_zone_name())
                && z != local
            {
                return None;
            }
            parse_reset(when, now).map(|t| t.timestamp_millis())
        });
        out.push(UsageWindow {
            name,
            used_percent: pct,
            resets_at,
            status: None,
            observed_at: None,
        });
    }
    out
}

/// 이 맥의 IANA 시간대 이름(TZ 환경 변수 또는 /etc/localtime 링크). 모르면 None(검사 생략).
fn local_zone_name() -> Option<String> {
    if let Ok(tz) = std::env::var("TZ") {
        let tz = tz.trim_start_matches(':').to_string();
        if tz.contains('/') {
            return Some(tz);
        }
    }
    let link = std::fs::read_link("/etc/localtime").ok()?;
    let s = link.to_string_lossy();
    s.split("zoneinfo/").nth(1).map(str::to_string)
}

fn window_name(label: &str) -> Option<String> {
    if label == "session" {
        return Some("five_hour".into());
    }
    let inner = label.strip_prefix("week")?.trim();
    if inner.is_empty() || inner == "(all models)" {
        return Some("seven_day".into());
    }
    let model: String = inner
        .trim_matches(|c| c == '(' || c == ')')
        .split_whitespace()
        .next()?
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase();
    (!model.is_empty()).then(|| format!("seven_day_{model}"))
}

/// "Nov 26 at 7:49am", "Dec 1 at 8pm", "7:49am"(오늘) → 현지 시각. 지난 시각이면 다음 해(날짜 있음)·다음 날(시각만).
fn parse_reset(s: &str, now: DateTime<Local>) -> Option<DateTime<Local>> {
    let (date_part, time_part) = match s.split_once(" at ") {
        Some((d, t)) => (Some(d.trim()), t.trim()),
        None => (None, s.trim()),
    };
    let t = time_part.to_ascii_lowercase();
    let (clock, pm) = if let Some(c) = t.strip_suffix("pm") {
        (c, true)
    } else {
        let c = t.strip_suffix("am")?;
        (c, false)
    };
    let (h, m) = match clock.split_once(':') {
        Some((h, m)) => (h.parse::<u32>().ok()?, m.parse::<u32>().ok()?),
        None => (clock.parse::<u32>().ok()?, 0),
    };
    if !(1..=12).contains(&h) {
        return None;
    }
    let hour = (h % 12) + if pm { 12 } else { 0 };
    let time = NaiveTime::from_hms_opt(hour, m, 0)?;
    match date_part {
        Some(d) => {
            let mut it = d.split_whitespace();
            let month = month_number(it.next()?)?;
            let day: u32 = it.next()?.trim_end_matches(',').parse().ok()?;
            let mut year = now.year();
            let mut date = NaiveDate::from_ymd_opt(year, month, day)?;
            if Local.from_local_datetime(&date.and_time(time)).single()?
                < now - chrono::Duration::days(1)
            {
                year += 1;
                date = NaiveDate::from_ymd_opt(year, month, day)?;
            }
            Local.from_local_datetime(&date.and_time(time)).earliest()
        }
        None => {
            let today = Local
                .from_local_datetime(&now.date_naive().and_time(time))
                .earliest()?;
            Some(if today < now {
                today + chrono::Duration::days(1)
            } else {
                today
            })
        }
    }
}

fn month_number(m: &str) -> Option<u32> {
    let m = m.to_ascii_lowercase();
    [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ]
    .iter()
    .position(|x| m.starts_with(x))
    .map(|i| i as u32 + 1)
}

/// Claude CLI로 /usage를 한 번 읽는다(모델 호출 없음). 출력은 `--output-format json`의 result.
/// `/usage`에서 사용량을 못 찾았을 때 폰에 보일 이유. 출력 내용은 싣지 않는다.
pub fn usage_failure_reason(v: &Value, text: &str, stderr: &[u8]) -> &'static str {
    let err = String::from_utf8_lossy(stderr).to_lowercase();
    let all = format!("{} {err}", text.to_lowercase());
    let auth = ["login", "log in", "oauth", "unauthorized", "401", "expired", "authenticate"];
    if auth.iter().any(|k| all.contains(k)) {
        "Claude 로그인이 만료된 것 같아요. 맥에서 사용량용 Claude 설정 폴더로 다시 로그인하세요"
    } else if v.is_null() {
        "claude가 알 수 없는 출력을 냈어요(실행 오류)"
    } else {
        "사용량 문구 형식이 바뀌어 읽지 못했어요(notifier 업데이트 필요)"
    }
}

pub async fn read_claude_usage(
    claude_bin: &Path,
    config_dir: &Path,
    work_dir: &Path,
) -> Result<Vec<UsageWindow>> {
    std::fs::create_dir_all(work_dir).ok();
    let out = tokio::time::timeout(
        Duration::from_secs(60),
        tokio::process::Command::new(claude_bin)
            .args([
                "-p",
                "/usage",
                "--output-format",
                "json",
                "--setting-sources",
                "project",
                "--strict-mcp-config",
            ])
            .env("CLAUDE_CONFIG_DIR", config_dir)
            .env("CLAUDE_CODE_DISABLE_CLAUDE_MDS", "1")
            .current_dir(work_dir)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| anyhow::anyhow!("맥에서 사용량 조회가 60초 안에 끝나지 않았어요"))?
    .map_err(|e| anyhow::anyhow!("claude 실행 파일을 실행하지 못했어요({e})"))?;
    let v: Value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    let text = v.get("result").and_then(Value::as_str).unwrap_or("");
    let windows = parse_claude_usage(text, Local::now());
    if windows.is_empty() {
        anyhow::bail!("{}", usage_failure_reason(&v, text, &out.stderr));
    }
    Ok(windows)
}

// ---------- Gemini 사용량(agy /usage 출력) ----------

/// `agy -p /usage` 출력(탭 구분)에서 Gemini 모델의 사용량 창을 뽑는다.
/// 예: "Gemini Models\tFive Hour Limit Remaining\t99%\t2026-12-01T18:05:23Z"
/// 남은 비율을 사용 비율로 바꾼다. 초기화 시각이 1970년(쓰지 않은 창)이면 없음으로 둔다.
/// Antigravity 안의 다른 회사 모델("Claude and GPT models")은 각 구독과 무관해 넣지 않는다.
pub fn parse_gemini_usage(text: &str) -> Vec<UsageWindow> {
    let mut out: Vec<UsageWindow> = Vec::new();
    for line in text.lines() {
        let f: Vec<&str> = line.split('\t').map(str::trim).collect();
        let [group, label, pct, reset] = f.as_slice() else {
            continue;
        };
        if !group.to_ascii_lowercase().starts_with("gemini") {
            continue;
        }
        let l = label.to_ascii_lowercase();
        let name = if l.contains("five hour") || l.contains("5 hour") {
            "five_hour"
        } else if l.contains("weekly") {
            "seven_day"
        } else {
            continue;
        };
        let Some(remaining) = pct.strip_suffix('%').and_then(|p| p.trim().parse::<f64>().ok()) else {
            continue;
        };
        let resets_at = DateTime::parse_from_rfc3339(reset)
            .ok()
            .map(|t| t.timestamp_millis())
            .filter(|ms| *ms > 0);
        if out.iter().any(|w| w.name == name) {
            continue;
        }
        out.push(UsageWindow {
            name: name.into(),
            used_percent: (100.0 - remaining).clamp(0.0, 100.0),
            resets_at,
            status: None,
            observed_at: None,
        });
    }
    out
}

/// agy로 /usage를 한 번 읽는다(모델 호출 없음). agy의 로그인(맥 키체인)이 필요하다.
/// 폰의 '사용량 새로고침'을 누를 때만 부른다(자동으로 주기적으로 묻지 않음).
pub async fn read_gemini_usage(agy_bin: &Path, work_dir: &Path) -> Result<Vec<UsageWindow>> {
    std::fs::create_dir_all(work_dir).ok();
    // 로그인이 풀렸으면 agy가 60초 동안 로그인을 기다린 뒤 끝나므로 그보다 길게 기다려 이유를 받는다
    let out = tokio::time::timeout(
        Duration::from_secs(75),
        tokio::process::Command::new(agy_bin)
            .args(["-p", "/usage"])
            .current_dir(work_dir)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| anyhow::anyhow!("맥에서 Gemini 사용량 조회가 75초 안에 끝나지 않았어요"))?
    .map_err(|e| anyhow::anyhow!("agy 실행 파일을 실행하지 못했어요({e})"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let windows = parse_gemini_usage(&text);
    if windows.is_empty() {
        let err = String::from_utf8_lossy(&out.stderr).to_ascii_lowercase();
        if err.contains("authentication") || err.contains("log in") {
            anyhow::bail!("맥에서 agy 로그인이 필요해요(터미널에서 agy 실행)");
        }
        anyhow::bail!("agy /usage 출력에서 사용량을 찾지 못했어요(형식이 바뀌었을 수 있음)");
    }
    Ok(windows)
}

// ---------- Codex 기록 ----------

/// Codex 기록 파일 하나의 읽기 상태.
#[derive(Debug, Default)]
pub struct CodexFile {
    offset: u64,
    line_no: u64,
    session_id: Option<String>,
    awaiting_approval: bool,
    /// Codex가 스스로 만든 하위 스레드(실행 검토 guardian_review 등): 이벤트를 상위 스레드의 활동으로만 반영
    subagent: bool,
}

/// session_meta가 하위 스레드면 상위 스레드 ID.
fn codex_parent_thread(meta: &Value) -> Option<String> {
    let parent = meta
        .get("parent_thread_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    // thread_source는 값이 여러 가지일 수 있어(cli 등) 판정에 쓰지 않는다
    let is_sub = meta.get("source").and_then(|s| s.get("subagent")).is_some();
    match parent {
        Some(p) => Some(p.to_string()),
        // 상위를 모르는 하위 스레드는 빈 문자열(이벤트를 버림)
        None if is_sub => Some(String::new()),
        None => None,
    }
}

/// Codex 기록 한 줄 → 이벤트. 세션 ID는 파일 첫 줄(session_meta)에서 얻는다.
pub fn codex_line_events(line: &Value, st: &mut CodexFile) -> Vec<EventKind> {
    let ty = line.get("type").and_then(Value::as_str).unwrap_or("");
    let p = line.get("payload").cloned().unwrap_or(Value::Null);
    if ty == "session_meta" {
        // 이어 붙은 기록(fork·resume)의 두 번째 session_meta로 세션 ID가 바뀌지 않게
        if st.session_id.is_none() {
            match codex_parent_thread(&p) {
                Some(parent) => {
                    st.subagent = true;
                    st.session_id = Some(parent).filter(|s| !s.is_empty());
                }
                None => st.session_id = p.get("id").and_then(Value::as_str).map(str::to_string),
            }
        }
        // 하위 스레드는 따로 세션으로 세우지 않는다(상위 스레드 제목도 건드리지 않음)
        if st.subagent {
            return vec![];
        }
        let cwd = p.get("cwd").and_then(Value::as_str).unwrap_or("");
        return vec![EventKind::SessionStarted {
            title: title_from_cwd(cwd),
        }];
    }
    if ty != "event_msg" {
        return vec![];
    }
    let pty = p.get("type").and_then(Value::as_str).unwrap_or("");
    match pty {
        // 하위 스레드의 턴은 상위 스레드가 일하는 중이라는 표시일 뿐(상위의 지시 대기·진행 수를 바꾸지 않음)
        "task_started" | "task_complete" | "turn_aborted" if st.subagent => {
            vec![EventKind::SubagentActivity]
        }
        // 하위 스레드의 승인 요청은 상위 상태로 옮기지 않는다(해제 신호가 상위와 섞임)
        t if st.subagent && (t.ends_with("approval_request") || t == "request_user_input") => {
            vec![]
        }
        "task_started" => vec![EventKind::UserPrompt],
        "task_complete" | "turn_aborted" => {
            st.awaiting_approval = false;
            vec![EventKind::TurnEnded]
        }
        t if t.ends_with("approval_request") || t == "request_user_input" => {
            st.awaiting_approval = true;
            vec![EventKind::PermissionRequested {
                detail: Some("승인".into()),
            }]
        }
        // 승인한 명령·패치가 시작·끝나면 대기 해제
        "exec_command_begin" | "exec_command_end" | "patch_apply_begin" | "patch_apply_end"
            if st.awaiting_approval =>
        {
            st.awaiting_approval = false;
            vec![EventKind::PermissionResolved]
        }
        "token_count" => {
            let mut out = vec![];
            if std::mem::take(&mut st.awaiting_approval) {
                // 승인 뒤 모델이 다시 응답함 = 대기 해제
                out.push(EventKind::PermissionResolved);
            }
            if let Some(rl) = p.get("rate_limits") {
                // 이 줄이 기록된 시각 = 관측 시각
                let observed_at = line
                    .get("timestamp")
                    .and_then(Value::as_str)
                    .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
                    .map(|t| t.timestamp_millis());
                let windows: Vec<UsageWindow> = ["primary", "secondary"]
                    .iter()
                    .filter_map(|k| rl.get(*k))
                    .filter_map(|w| {
                        let pct = w.get("used_percent")?.as_f64()?;
                        let minutes = w.get("window_minutes").and_then(Value::as_i64).unwrap_or(0);
                        let name = match minutes {
                            300 => "five_hour".to_string(),
                            10080 => "seven_day".to_string(),
                            m => format!("window_{m}m"),
                        };
                        let resets_at =
                            w.get("resets_at").and_then(Value::as_i64).map(|s| s * 1000);
                        Some(UsageWindow {
                            name,
                            used_percent: pct.clamp(0.0, 100.0),
                            resets_at,
                            status: None,
                            observed_at,
                        })
                    })
                    .collect();
                if !windows.is_empty() {
                    out.push(EventKind::UsageReported { windows });
                }
            }
            out
        }
        _ => vec![],
    }
}

/// Codex 세션 폴더를 지켜본다. 최근 수정된 기록 파일의 새 줄만 읽어 이벤트로 넣는다.
pub struct CodexWatcher {
    root: PathBuf,
    files: HashMap<PathBuf, CodexFile>,
    bootstrapped: bool,
    last_heartbeat: Option<std::time::Instant>,
}

/// Codex 턴 시작 줄을 이 시간(밀리초) 안에 읽었을 때만 새 지시로 본다.
const CODEX_PROMPT_FRESH_MS: i64 = 2 * 60_000;

/// 이 시간 안에 바뀐 기록 파일만 읽는다(옛 세션은 무시).
const CODEX_RECENT: Duration = Duration::from_secs(6 * 3600);

impl CodexWatcher {
    pub fn new(codex_home: &Path) -> Self {
        Self {
            root: codex_home.join("sessions"),
            files: HashMap::new(),
            bootstrapped: false,
            last_heartbeat: None,
        }
    }

    /// 가장 최근 기록 파일(나이 무관).
    fn newest_file(&self) -> Option<PathBuf> {
        let mut best: Option<(SystemTime, PathBuf)> = None;
        let mut stack = vec![self.root.clone()];
        while let Some(dir) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&dir) else {
                continue;
            };
            for e in rd.flatten() {
                let path = e.path();
                let Ok(meta) = e.metadata() else { continue };
                if meta.is_dir() {
                    stack.push(path);
                } else if path.file_name().is_some_and(|n| {
                    let n = n.to_string_lossy();
                    n.starts_with("rollout-") && n.ends_with(".jsonl")
                }) {
                    let m = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                    if best.as_ref().is_none_or(|(b, _)| m > *b) {
                        best = Some((m, path));
                    }
                }
            }
        }
        best.map(|(_, p)| p)
    }

    /// 시작 때 한 번: 최근 사용이 없어도 마지막으로 기록된 사용량을 '○시간 전' 값으로 보여 준다.
    async fn bootstrap_usage(&self, svc: &Service) -> Result<()> {
        let Some(path) = self.newest_file() else {
            return Ok(());
        };
        let mut f = std::io::BufReader::new(std::fs::File::open(&path)?);
        let mut last: Option<(usize, Vec<UsageWindow>)> = None;
        let mut scratch = CodexFile::default();
        let mut buf = Vec::new();
        let mut i = 0;
        loop {
            let l = read_line_bounded(&mut f, &mut buf, MAX_LINE_BYTES)?;
            if l.consumed == 0 {
                break;
            }
            i += 1;
            if l.too_long {
                continue;
            }
            let line = String::from_utf8_lossy(&buf);
            if !line.contains("\"rate_limits\"") {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            for k in codex_line_events(&v, &mut scratch) {
                if let EventKind::UsageReported { windows } = k {
                    last = Some((i, windows));
                }
            }
        }
        if let Some((line_no, windows)) = last {
            let ev = ProviderEvent {
                provider: CODEX.into(),
                session_id: "-".into(),
                event_id: format!(
                    "codex-boot:{}:{line_no}",
                    path.file_name().unwrap_or_default().to_string_lossy()
                ),
                kind: EventKind::UsageReported { windows },
            };
            svc.ingest(&ev).await.map_err(|e| anyhow::anyhow!("{e}"))?;
        }
        Ok(())
    }

    fn recent_files(&self) -> Vec<PathBuf> {
        let mut out = vec![];
        let cutoff = SystemTime::now() - CODEX_RECENT;
        let mut stack = vec![self.root.clone()];
        while let Some(dir) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&dir) else {
                continue;
            };
            for e in rd.flatten() {
                let path = e.path();
                let Ok(meta) = e.metadata() else { continue };
                if meta.is_dir() {
                    // 폴더 수정 시각은 파일에 이어 쓸 때 바뀌지 않으므로(오래 도는 세션) 걸러 내지 않는다
                    stack.push(path);
                } else if path.extension().is_some_and(|x| x == "jsonl")
                    && path
                        .file_name()
                        .is_some_and(|n| n.to_string_lossy().starts_with("rollout-"))
                    && meta.modified().map(|m| m >= cutoff).unwrap_or(false)
                {
                    out.push(path);
                }
            }
        }
        out
    }

    async fn poll_file(&mut self, svc: &Service, path: &Path) -> Result<usize> {
        let st = self.files.entry(path.to_path_buf()).or_default();
        let lines = read_new_lines(path, st)?;
        let mut n = 0;
        for (line_no, text) in lines {
            // 대화 내용 줄은 해석하지 않는다(필요한 종류만)
            if !(text.contains("\"session_meta\"") || text.contains("\"event_msg\"")) {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            // 서버 재시작 등으로 늦게 읽은 줄의 턴 시작은 지금의 새 지시가 아니다(정리 기준이 어긋남)
            let stale = v
                .get("timestamp")
                .and_then(Value::as_str)
                .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
                .is_none_or(|t| svc.now() - t.timestamp_millis() > CODEX_PROMPT_FRESH_MS);
            for (i, mut kind) in codex_line_events(&v, st).into_iter().enumerate() {
                let Some(sid) = st.session_id.clone() else {
                    continue;
                };
                if stale && kind == EventKind::UserPrompt {
                    kind = EventKind::TurnStarted;
                }
                let ev = ProviderEvent {
                    provider: CODEX.into(),
                    session_id: sid,
                    // 파일·줄 번호로 멱등 키: 서버를 다시 켜도 같은 줄을 두 번 반영하지 않음
                    event_id: format!(
                        "codex:{}:{line_no}:{i}",
                        path.file_name().unwrap_or_default().to_string_lossy()
                    ),
                    kind,
                };
                match svc.ingest(&ev).await {
                    Ok(_) => n += 1,
                    Err(e) => {
                        tracing::warn!("Codex 이벤트 반영 실패({}:{line_no}): {e}", path.display())
                    }
                }
            }
        }
        Ok(n)
    }

    /// 한 번 훑어 새 줄을 반영한다. 반영한 이벤트 수.
    pub async fn poll(&mut self, svc: &Service) -> Result<usize> {
        if !self.bootstrapped {
            self.bootstrapped = true;
            if let Err(e) = self.bootstrap_usage(svc).await {
                tracing::warn!("Codex 마지막 사용량 읽기 실패: {e:#}");
            }
        }
        let mut n = 0;
        let recent = self.recent_files();
        // 6시간 넘게 안 바뀐 파일의 읽기 상태는 버린다
        self.files.retain(|p, _| recent.contains(p));
        for path in recent {
            match self.poll_file(svc, &path).await {
                Ok(k) => n += k,
                // 한 파일의 오류가 나머지 파일·하트비트를 막지 않게
                Err(e) => tracing::warn!("Codex 기록 읽기 실패({}): {e:#}", path.display()),
            }
        }
        // 지켜보는 중이라는 신호(갱신 지연 판단용): 1분에 한 번, 멱등 키 없이
        if self
            .last_heartbeat
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(60))
        {
            self.last_heartbeat = Some(std::time::Instant::now());
            svc.heartbeat(CODEX).await?;
        }
        Ok(n)
    }
}

/// 지난번 읽은 곳부터 완성된 줄(끝에 \n)만 읽는다. (줄 번호, 내용)
fn read_new_lines(path: &Path, st: &mut CodexFile) -> Result<Vec<(u64, String)>> {
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    if len < st.offset {
        // 파일이 줄었으면(교체) 처음부터
        *st = CodexFile::default();
    }
    f.seek(SeekFrom::Start(st.offset))?;
    let mut r = std::io::BufReader::new(f);
    let mut out = vec![];
    let mut kept = 0usize;
    let mut buf = Vec::new();
    // 한 번에 모으는 양을 제한한다(서버를 막 켰을 때 큰 기록 파일을 통째로 메모리에 올리지 않게).
    // 남은 줄은 다음 확인(5초 뒤)에 이어서 읽는다.
    while kept < MAX_BATCH_BYTES {
        let line = read_line_bounded(&mut r, &mut buf, MAX_LINE_BYTES)?;
        if !line.complete {
            break; // 아직 쓰는 중인 마지막 줄은 다음에
        }
        st.offset += line.consumed as u64;
        st.line_no += 1;
        // 아주 긴 줄(이미지 등)은 건너뛴다. 깨진 글자는 대체 문자로(오류로 멈추지 않게)
        if !line.too_long {
            kept += buf.len();
            out.push((
                st.line_no,
                String::from_utf8_lossy(&buf).trim_end().to_string(),
            ));
        }
    }
    Ok(out)
}

/// 이보다 긴 기록 줄은 읽지 않는다(사용량·상태 줄은 몇 KB 이하).
const MAX_LINE_BYTES: usize = 1 << 20;
/// 한 번에 모으는 줄의 총량.
const MAX_BATCH_BYTES: usize = 16 << 20;

struct BoundedLine {
    /// 파일에서 소비한 바이트(줄바꿈 포함).
    consumed: usize,
    /// 줄바꿈으로 끝났는지(아니면 파일 끝에서 아직 쓰는 중).
    complete: bool,
    /// 한도를 넘어 buf에 일부만 담았는지.
    too_long: bool,
}

/// 한 줄을 읽되 `max` 바이트까지만 buf에 담는다(긴 줄도 메모리를 한도 이상 쓰지 않고 건너뜀).
fn read_line_bounded(
    r: &mut impl BufRead,
    buf: &mut Vec<u8>,
    max: usize,
) -> std::io::Result<BoundedLine> {
    buf.clear();
    let mut consumed = 0;
    let mut too_long = false;
    loop {
        let chunk = r.fill_buf()?;
        if chunk.is_empty() {
            return Ok(BoundedLine { consumed, complete: false, too_long });
        }
        let (take, done) = match chunk.iter().position(|&b| b == b'\n') {
            Some(i) => (i + 1, true),
            None => (chunk.len(), false),
        };
        let room = max.saturating_sub(buf.len());
        if take > room {
            too_long = true;
        }
        buf.extend_from_slice(&chunk[..take.min(room)]);
        r.consume(take);
        consumed += take;
        if done {
            return Ok(BoundedLine { consumed, complete: true, too_long });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn at(s: &str) -> DateTime<Local> {
        Local
            .from_local_datetime(
                &chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap(),
            )
            .unwrap()
    }

    #[test]
    fn parses_gemini_usage_text() {
        let text = "Gemini Models\tWeekly Limit Remaining\t100%\t2026-12-08T13:05:23Z\n\
                    Gemini Models\tFive Hour Limit Remaining\t73%\t2026-12-01T18:05:23Z\n\
                    Claude and GPT models\tWeekly Limit Remaining\t40%\t1970-01-01T00:00:00Z\n\
                    엉뚱한 줄\n";
        let w = parse_gemini_usage(text);
        assert_eq!(w.len(), 2);
        assert_eq!((w[0].name.as_str(), w[0].used_percent), ("seven_day", 0.0));
        assert_eq!((w[1].name.as_str(), w[1].used_percent), ("five_hour", 27.0));
        assert_eq!(
            w[1].resets_at,
            Some(DateTime::parse_from_rfc3339("2026-12-01T18:05:23Z").unwrap().timestamp_millis())
        );
        // 쓰지 않은 창(1970년 초기화)은 시각 없음
        let unused = parse_gemini_usage("Gemini Models\tFive Hour Limit Remaining\t100%\t1970-01-01T00:00:00Z");
        assert_eq!(unused[0].resets_at, None);
        assert!(parse_gemini_usage("").is_empty());
    }

    #[test]
    fn parses_usage_text() {
        let text = "You are currently using your subscription to power your Claude Code usage\n\n\
                    Current session: 21% used · resets Nov 26 at 7:49am (Asia/Seoul)\n\
                    Current week (all models): 42% used · resets Dec 1 at 8:59pm (Asia/Seoul)\n\
                    Current week (Opus only): 3.5% used · resets Dec 1 at 9pm (Asia/Seoul)";
        let now = at("2026-11-26 03:00");
        let w = parse_claude_usage(text, now);
        assert_eq!(w.len(), 3);
        assert_eq!((w[0].name.as_str(), w[0].used_percent), ("five_hour", 21.0));
        assert_eq!(
            w[0].resets_at,
            Some(at("2026-11-26 07:49").timestamp_millis())
        );
        assert_eq!((w[1].name.as_str(), w[1].used_percent), ("seven_day", 42.0));
        assert_eq!(
            w[1].resets_at,
            Some(at("2026-12-01 20:59").timestamp_millis())
        );
        assert_eq!(
            (w[2].name.as_str(), w[2].used_percent),
            ("seven_day_opus", 3.5)
        );
        assert_eq!(
            w[2].resets_at,
            Some(at("2026-12-01 21:00").timestamp_millis())
        );
    }

    #[test]
    fn reset_across_year_and_time_only() {
        let now = at("2026-12-30 10:00");
        assert_eq!(
            parse_reset("Jan 2 at 12am", now),
            Some(at("2027-01-02 00:00"))
        );
        assert_eq!(parse_reset("9am", now), Some(at("2026-12-31 09:00")));
        assert_eq!(parse_reset("11:30am", now), Some(at("2026-12-30 11:30")));
        assert!(parse_claude_usage("Not logged in", now).is_empty());
        // "<1%"는 0으로, 모르는 줄은 무시
        let w = parse_claude_usage(
            "Current session: <1% used · resets 9am\nSomething else: 5% used",
            now,
        );
        assert_eq!(w.len(), 1);
        assert_eq!((w[0].name.as_str(), w[0].used_percent), ("five_hour", 0.0));
    }

    #[test]
    fn long_lines_are_skipped_without_buffering_them() {
        let data = format!("short\n{}\nnext\npartial", "x".repeat(100));
        let mut r = std::io::BufReader::with_capacity(8, data.as_bytes());
        let mut buf = Vec::new();
        let a = read_line_bounded(&mut r, &mut buf, 10).unwrap();
        assert!(a.complete && !a.too_long && buf == b"short\n");
        let b = read_line_bounded(&mut r, &mut buf, 10).unwrap();
        assert!(b.complete && b.too_long && b.consumed == 101 && buf.len() == 10);
        let c = read_line_bounded(&mut r, &mut buf, 10).unwrap();
        assert!(c.complete && buf == b"next\n");
        let d = read_line_bounded(&mut r, &mut buf, 10).unwrap();
        assert!(!d.complete && d.consumed == 7);
    }

    #[test]
    fn stop_with_background_agent_stays_running() {
        let stop = |bg: Value| {
            claude_hook_action(&json!({"session_id": "s", "hook_event_name": "Stop", "background_tasks": bg})).1
        };
        assert_eq!(stop(json!([])), HookAction::Ingest(vec![EventKind::TurnEnded]));
        // 끝나지 않는 셸(서버 등)은 세지 않는다
        assert_eq!(
            stop(json!([{"id": "b1", "type": "shell", "status": "running", "command": "npm run dev"}])),
            HookAction::Ingest(vec![EventKind::TurnEnded])
        );
        assert_eq!(
            stop(json!([{"id": "a1", "type": "subagent", "status": "running", "agent_type": "general-purpose"}])),
            HookAction::Ingest(vec![EventKind::TurnStarted])
        );
        assert_eq!(
            stop(json!([{"id": "a1", "type": "subagent", "status": "completed"}])),
            HookAction::Ingest(vec![EventKind::TurnEnded])
        );
    }

    #[test]
    fn usage_failure_reasons() {
        let v = serde_json::json!({"result": "Please run /login · OAuth token expired"});
        assert!(usage_failure_reason(&v, v["result"].as_str().unwrap(), b"").contains("로그인"));
        assert!(usage_failure_reason(&Value::Null, "", b"Error: 401 Unauthorized").contains("로그인"));
        assert!(usage_failure_reason(&Value::Null, "", b"").contains("알 수 없는 출력"));
        let v = serde_json::json!({"result": "Usage dashboard moved"});
        assert!(usage_failure_reason(&v, "Usage dashboard moved", b"").contains("형식"));
    }

    #[test]
    fn hook_mapping() {
        let base = |ev: &str| json!({"session_id": "s1", "cwd": "/Users/x/proj/my-app", "hook_event_name": ev});
        assert_eq!(
            claude_hook_action(&base("SessionStart")),
            (
                Some("s1".into()),
                HookAction::Ingest(vec![EventKind::SessionStarted {
                    title: "my-app".into()
                }])
            )
        );
        assert_eq!(
            claude_hook_action(&base("UserPromptSubmit")).1,
            HookAction::Ingest(vec![EventKind::UserPrompt])
        );
        // 백그라운드 작업 완료 알림이 프롬프트로 들어오면 턴 재개일 뿐 새 지시가 아니다
        let mut note = base("UserPromptSubmit");
        note["prompt"] = json!("\n<task-notification>\n<task-id>x</task-id>");
        assert_eq!(
            claude_hook_action(&note).1,
            HookAction::Ingest(vec![EventKind::TurnStarted])
        );
        note["prompt"] = json!("이 <task-notification> 태그가 뭐야?");
        assert_eq!(
            claude_hook_action(&note).1,
            HookAction::Ingest(vec![EventKind::UserPrompt])
        );
        assert_eq!(
            claude_hook_action(&base("StopFailure")).1,
            HookAction::Ingest(vec![EventKind::TurnEnded])
        );
        assert!(
            matches!(claude_hook_action(&base("SessionEnd")).1, HookAction::Ingest(v) if matches!(v[0], EventKind::SessionEnded { .. }))
        );
        // PermissionRequest는 폰 답을 기다리는 별도 경로(claude_answer)
        assert_eq!(
            claude_hook_action(&base("PermissionRequest")).1,
            HookAction::Ignore
        );
        let mut perm = base("Notification");
        perm["notification_type"] = json!("permission_prompt");
        assert!(
            matches!(claude_hook_action(&perm).1, HookAction::Ingest(v) if matches!(v[0], EventKind::PermissionRequested { .. }))
        );
        assert_eq!(
            claude_hook_action(&base("Stop")).1,
            HookAction::Ingest(vec![EventKind::TurnEnded])
        );
        let mut ask = base("PreToolUse");
        ask["tool_name"] = json!("AskUserQuestion");
        assert!(
            matches!(claude_hook_action(&ask).1, HookAction::Ingest(v) if matches!(v[0], EventKind::PermissionRequested { .. }))
        );
        let mut bash = base("PreToolUse");
        bash["tool_name"] = json!("Bash");
        assert_eq!(claude_hook_action(&bash).1, HookAction::Ignore);
        let mut idle = base("Notification");
        idle["notification_type"] = json!("idle_prompt");
        assert_eq!(
            claude_hook_action(&idle).1,
            HookAction::Ingest(vec![EventKind::TurnEnded])
        );
        let mut other = base("Notification");
        other["notification_type"] = json!("auth_success");
        assert_eq!(claude_hook_action(&other).1, HookAction::Ignore);
        assert_eq!(
            claude_hook_action(&base("PostToolUse")).1,
            HookAction::ToolFinished
        );
        assert_eq!(
            claude_hook_action(&json!({"hook_event_name": "Stop"})).0,
            None
        );
    }

    #[test]
    fn codex_lines() {
        let mut st = CodexFile::default();
        let meta = json!({"type": "session_meta", "payload": {"id": "c-1", "cwd": "/w/api-tests"}});
        assert_eq!(
            codex_line_events(&meta, &mut st),
            vec![EventKind::SessionStarted {
                title: "api-tests".into()
            }]
        );
        assert_eq!(st.session_id.as_deref(), Some("c-1"));
        let started = json!({"type": "event_msg", "payload": {"type": "task_started"}});
        assert_eq!(
            codex_line_events(&started, &mut st),
            vec![EventKind::UserPrompt]
        );
        let approval = json!({"type": "event_msg", "payload": {"type": "exec_approval_request"}});
        assert!(matches!(
            codex_line_events(&approval, &mut st)[0],
            EventKind::PermissionRequested { .. }
        ));
        let tc = json!({"type": "event_msg", "payload": {"type": "token_count", "rate_limits": {
            "primary": {"used_percent": 35.0, "window_minutes": 300, "resets_at": 1795544023},
            "secondary": {"used_percent": 20.0, "window_minutes": 10080, "resets_at": 1795704389}}}});
        let evs = codex_line_events(&tc, &mut st);
        assert_eq!(evs[0], EventKind::PermissionResolved);
        let EventKind::UsageReported { windows } = &evs[1] else {
            panic!()
        };
        assert_eq!(
            (
                windows[0].name.as_str(),
                windows[0].used_percent,
                windows[0].resets_at
            ),
            ("five_hour", 35.0, Some(1795544023000))
        );
        assert_eq!(windows[1].name, "seven_day");
        let done = json!({"type": "event_msg", "payload": {"type": "task_complete", "last_agent_message": "비밀"}});
        assert_eq!(
            codex_line_events(&done, &mut st),
            vec![EventKind::TurnEnded]
        );
        let msg = json!({"type": "response_item", "payload": {"type": "message"}});
        assert!(codex_line_events(&msg, &mut st).is_empty());
    }

    #[test]
    fn codex_subagent_threads_count_as_parent_activity() {
        // Codex가 스스로 만든 실행 검토 스레드: 상위 스레드의 활동으로만
        let mut st = CodexFile::default();
        let meta = json!({"type": "session_meta", "payload": {"id": "g-1", "cwd": "/w/x",
            "thread_source": "guardian_review", "source": {"subagent": {"other": "guardian"}},
            "parent_thread_id": "c-1"}});
        assert!(codex_line_events(&meta, &mut st).is_empty());
        assert_eq!(st.session_id.as_deref(), Some("c-1"));
        for t in ["task_started", "task_complete", "turn_aborted"] {
            let l = json!({"type": "event_msg", "payload": {"type": t}});
            assert_eq!(codex_line_events(&l, &mut st), vec![EventKind::SubagentActivity]);
        }
        // 이어 붙은 기록의 두 번째 session_meta도 상위 제목을 바꾸지 않는다
        assert!(codex_line_events(&meta, &mut st).is_empty());
        // 하위 스레드의 승인 요청은 상위로 옮기지 않는다
        let ap = json!({"type": "event_msg", "payload": {"type": "exec_approval_request"}});
        assert!(codex_line_events(&ap, &mut st).is_empty());
        // 상위를 모르는 하위 스레드는 버린다
        let mut st = CodexFile::default();
        let meta = json!({"type": "session_meta", "payload": {"id": "g-2", "thread_source": "guardian_review",
            "source": {"subagent": {"other": "guardian"}}}});
        codex_line_events(&meta, &mut st);
        assert_eq!(st.session_id, None);
        // thread_source만 낯선 값(예: cli)이면 사용자 스레드로 본다
        let mut st = CodexFile::default();
        let meta = json!({"type": "session_meta", "payload": {"id": "c-3", "thread_source": "cli", "source": "cli"}});
        assert_eq!(codex_line_events(&meta, &mut st).len(), 1);
        assert_eq!((st.session_id.as_deref(), st.subagent), (Some("c-3"), false));
        // 사용자 스레드는 그대로
        let mut st = CodexFile::default();
        let meta = json!({"type": "session_meta", "payload": {"id": "c-2", "thread_source": "user", "source": "vscode"}});
        assert_eq!(codex_line_events(&meta, &mut st).len(), 1);
        assert_eq!((st.session_id.as_deref(), st.subagent), (Some("c-2"), false));
    }

    #[test]
    fn reads_only_complete_lines() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("rollout-x.jsonl");
        std::fs::write(&p, "{\"a\":1}\n{\"b\":").unwrap();
        let mut st = CodexFile::default();
        let first = read_new_lines(&p, &mut st).unwrap();
        assert_eq!(first, vec![(1, "{\"a\":1}".to_string())]);
        std::fs::write(&p, "{\"a\":1}\n{\"b\":2}\n").unwrap();
        assert_eq!(
            read_new_lines(&p, &mut st).unwrap(),
            vec![(2, "{\"b\":2}".to_string())]
        );
        assert!(read_new_lines(&p, &mut st).unwrap().is_empty());
    }
}
