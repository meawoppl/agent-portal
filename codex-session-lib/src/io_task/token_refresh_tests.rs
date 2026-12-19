use super::*;
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

/// A fake `codex` that logs every line Portal writes to it. In `close`
/// mode it exits right after asking for the idle refresh.
fn fake_codex(dir: &Path, mode: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let log = dir.join("from-portal.log");
    let script = dir.join("codex");
    let body = format!(
        r#"#!/bin/sh
LOG='{log}'
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$LOG"
  id=$(printf '%s' "$line" | sed -n 's/^{{"id":\([0-9][0-9]*\),"method":.*/\1/p')
  method=$(printf '%s' "$line" | sed -n 's/^{{"id":[0-9]*,"method":"\([^"]*\)".*/\1/p')
  [ -z "$id" ] && continue
  case "$method" in
    thread/resume)
      printf '{{"id":%s,"error":{{"code":-32000,"message":"resume refused","data":{{"type":"modelProviderMismatch","modelProvider":"original","currentModelProvider":"current"}}}}}}\n' "$id" ;;
    thread/start)
      printf '{{"id":%s,"result":{{"approvalPolicy":"never","cwd":"/tmp","thread":{{"id":"thread-1"}}}}}}\n' "$id"
      printf '{{"id":"refresh-idle","method":"account/chatgptAuthTokens/refresh","params":{{"reason":"unauthorized","previousAccountId":"acct-secret"}}}}\n'
      if [ '{mode}' = checkpoint ]; then
        printf '{{"id":"managed-id","method":"item/commandExecution/requestApproval","params":{{"threadId":"thread-1","turnId":"turn-1","itemId":"item-1","command":"test","cwd":"/tmp","kind":"humanCommand","startedAtMs":0}}}}\n'
      fi
      [ '{mode}' = close ] && exit 0 ;;
    turn/start)
      printf '{{"id":%s,"result":{{"turn":{{"id":"turn-1","status":"inProgress"}}}}}}\n' "$id"
      printf '{{"id":"refresh-active","method":"account/chatgptAuthTokens/refresh","params":{{"reason":"unauthorized","previousAccountId":"acct-secret"}}}}\n' ;;
    *)
      printf '{{"id":%s,"result":{{}}}}\n' "$id" ;;
  esac
done
"#,
        log = log.display(),
    );
    std::fs::write(&script, body).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    (script, log)
}

fn config(dir: &Path, codex: std::path::PathBuf) -> SessionConfig {
    SessionConfig {
        claude_path: Some(codex),
        working_directory: dir.to_path_buf(),
        ..Default::default()
    }
}

/// Wait (bounded) for Portal's reply to the request `id`.
async fn reply_to(log: &Path, id: &str) -> String {
    let needle = format!(r#""id":"{id}""#);
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let lines = std::fs::read_to_string(log).unwrap_or_default();
            if let Some(line) = lines.lines().find(|l| l.contains(&needle)) {
                return line.to_string();
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no reply to {id}"))
}

fn assert_refused(reply: &str) {
    let reply: serde_json::Value = serde_json::from_str(reply).unwrap();
    assert_eq!(reply["error"]["code"], -32000, "{reply}");
    assert_eq!(reply["error"]["message"], TOKEN_REFRESH_UNSUPPORTED);
    assert!(reply.get("result").is_none());
}

#[tokio::test]
async fn native_checkpoints_negotiate_and_accept_only_one_time_decisions() {
    use shared::HumanDecision::{Allow, Cancel, Deny};
    for (decision, expected) in [
        (None, "cancel"),
        (Some(Allow), "accept"),
        (Some(Deny), "decline"),
        (Some(Cancel), "cancel"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (binary, log) = fake_codex(dir.path(), "checkpoint");
        let mut cfg = config(dir.path(), binary);
        cfg.managed_human_checkpoints = decision.is_some();
        let (tx, rx) = mpsc::unbounded_channel();
        let (events, mut stream) = mpsc::unbounded_channel();
        let task = tokio::spawn(codex_io_task(cfg, rx, events));
        if let Some(choice) = decision {
            let id = tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    match stream.recv().await.expect("app-server exited") {
                        IoEvent::Classified(session_lib::AgentOutput::PermissionRequest {
                            request_id,
                            ..
                        }) => break request_id,
                        IoEvent::Error(err) => panic!("app-server error: {err}"),
                        _ => {}
                    }
                }
            })
            .await
            .expect("expected native checkpoint");
            assert_ne!(id, "managed-id");
            tx.send(IoCommand::Permission {
                request_id: id,
                decision: PermissionDecision {
                    human_decision: Some(choice),
                    allow: choice == Allow,
                    ..Default::default()
                },
            })
            .unwrap();
        }
        let reply: serde_json::Value =
            serde_json::from_str(&reply_to(&log, "managed-id").await).unwrap();
        let result = reply["result"].as_object().expect("structured decision");
        assert_eq!(result.len(), 1);
        assert_eq!(result["decision"], expected);
        let lines = std::fs::read_to_string(log).unwrap();
        let init: serde_json::Value = serde_json::from_str(lines.lines().next().unwrap()).unwrap();
        let capabilities = &init["params"]["capabilities"];
        assert_eq!(
            capabilities["experimentalApi"].as_bool().unwrap_or(false),
            decision.is_some()
        );
        assert_eq!(
            capabilities["requiredHumanApproval"]
                .as_bool()
                .unwrap_or(false),
            decision.is_some()
        );
        drop(tx);
        task.await.unwrap();
    }
}

#[tokio::test]
async fn first_launch_reconcile_without_mapping_remains_possible_and_explicit() {
    let dir = tempfile::tempdir().unwrap();
    let (codex, _) = fake_codex(dir.path(), "serve");
    let mut config = config(dir.path(), codex);
    config.resume = true;
    let (_tx, command_rx) = mpsc::unbounded_channel();
    let (event_tx, mut events) = mpsc::unbounded_channel();
    let task = tokio::spawn(codex_io_task(config, command_rx, event_tx));
    let mut explained = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = events.recv().await {
            match event {
                IoEvent::RawOutput(value)
                    if value
                        .to_string()
                        .contains("No native Codex conversation mapping") =>
                {
                    explained = true
                }
                IoEvent::CodexThreadId(_) => break,
                IoEvent::Error(error) => panic!("first launch failed: {error}"),
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    assert!(explained);
    task.abort();
    let _ = task.await;
}

#[tokio::test]
async fn provider_resume_failure_is_visible_and_never_creates_a_fresh_thread() {
    let dir = tempfile::tempdir().unwrap();
    let (codex, log) = fake_codex(dir.path(), "serve");
    let mut config = config(dir.path(), codex);
    config.resume = true;
    config.codex_thread_id = Some("original-thread".into());
    config.codex_require_resume = false; // The ordinary path must be safe too.
    let (_tx, command_rx) = mpsc::unbounded_channel();
    let (event_tx, mut events) = mpsc::unbounded_channel();
    tokio::time::timeout(
        Duration::from_secs(5),
        codex_io_task(config, command_rx, event_tx),
    )
    .await
    .unwrap();
    let mut errors = vec![];
    while let Ok(event) = events.try_recv() {
        if let IoEvent::Error(error) = event {
            errors.push(error.to_string());
        }
    }
    assert!(
        errors
            .iter()
            .any(|error| error.contains("configured for current")
                && error.contains("No new conversation was created")),
        "{errors:?}"
    );
    let requests = std::fs::read_to_string(log).unwrap();
    assert!(requests.contains("thread/resume"));
    assert!(!requests.contains("thread/start"));
}

#[tokio::test]
async fn token_refresh_is_refused_while_idle_and_mid_turn() {
    let dir = tempfile::tempdir().unwrap();
    let (codex, log) = fake_codex(dir.path(), "serve");
    let (command_tx, command_rx) = mpsc::unbounded_channel();
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(codex_io_task(
        config(dir.path(), codex),
        command_rx,
        event_tx,
    ));

    assert_refused(&reply_to(&log, "refresh-idle").await);

    command_tx
        .send(IoCommand::UserInput {
            text: "hello".into(),
            reasoning_effort: None,
            delivered: None,
            display_event: None,
        })
        .unwrap();
    assert_refused(&reply_to(&log, "refresh-active").await);

    // One notice per refresh in the transcript, and no transport error:
    // the session kept running.
    let mut notices = 0;
    let collect = |event: IoEvent, notices: &mut usize| match event {
        IoEvent::Error(_) => panic!("transport error raised"),
        IoEvent::Classified(session_lib::AgentOutput::Visible(v))
            if v.to_string().contains("sign-in needs renewing") =>
        {
            *notices += 1
        }
        _ => {}
    };
    tokio::time::timeout(Duration::from_secs(20), async {
        while notices < 2 {
            let event = event_rx.recv().await.expect("event stream open");
            collect(event, &mut notices);
        }
    })
    .await
    .expect("a notice for each refresh");
    tokio::time::sleep(Duration::from_millis(300)).await;
    while let Ok(event) = event_rx.try_recv() {
        collect(event, &mut notices);
    }
    assert_eq!(notices, 2);

    // Exactly one reply to each request, and neither the account id nor
    // any token went back to Codex.
    let sent = std::fs::read_to_string(&log).unwrap();
    for id in ["refresh-idle", "refresh-active"] {
        let needle = format!(r#""id":"{id}""#);
        assert_eq!(
            sent.lines().filter(|l| l.contains(&needle)).count(),
            1,
            "{id}"
        );
    }
    assert!(!sent.contains("acct-secret"));
    task.abort();
}

/// Codex goes away right after asking: whether the reply fails to write
/// or the read sees EOF first, the task ends within a bound.
#[tokio::test]
async fn a_closed_transport_after_a_refresh_ends_the_task() {
    let dir = tempfile::tempdir().unwrap();
    let (codex, _log) = fake_codex(dir.path(), "close");
    let (_command_tx, command_rx) = mpsc::unbounded_channel();
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    tokio::time::timeout(
        Duration::from_secs(20),
        codex_io_task(config(dir.path(), codex), command_rx, event_tx),
    )
    .await
    .expect("the I/O task ends once Codex is gone");
    let ended = std::iter::from_fn(|| event_rx.try_recv().ok())
        .any(|event| matches!(event, IoEvent::Error(_) | IoEvent::Exited { .. }));
    assert!(ended, "the session hears that Codex is gone");
}
