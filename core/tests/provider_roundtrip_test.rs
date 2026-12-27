//! 在临时 Codex 主目录中，用本机 app-server 验证真实的存储格式与原 ID 恢复。
//! 显式提供 HALCYON_PROBE_CODEX 指向已安装的程序。使用回环模拟上游。
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use halcyon_core::{auto_repair::AutoRepair, migration, rewrite::ModelInfo};
use serde_json::{json, Value};
use wiremock::{
    matchers::{method, path},
    Mock, MockServer, ResponseTemplate,
};

fn server(root: &Path, action: impl FnOnce(&mut dyn FnMut(&str, Value) -> Value)) {
    let binary = std::env::var_os("HALCYON_PROBE_CODEX").expect("set HALCYON_PROBE_CODEX");
    let mut command = Command::new(binary);
    command.env_clear();
    for key in [
        "PATH",
        "PATHEXT",
        "SystemRoot",
        "WINDIR",
        "COMSPEC",
        "SystemDrive",
    ] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    for key in [
        "HOME",
        "USERPROFILE",
        "CODEX_HOME",
        "LOCALAPPDATA",
        "APPDATA",
        "TEMP",
        "TMP",
    ] {
        command.env(key, root);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let mut child = command
        .current_dir(root)
        .args(["app-server", "--listen", "stdio://"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Ok(value) = serde_json::from_str::<Value>(&line) {
                if tx.send(value).is_err() {
                    break;
                }
            }
        }
    });
    let mut id = 0;
    let mut rpc = |method: &str, params: Value| {
        id += 1;
        writeln!(
            stdin,
            "{}",
            json!({"id":id,"method":method,"params":params})
        )
        .unwrap();
        stdin.flush().unwrap();
        loop {
            let msg = rx
                .recv_timeout(Duration::from_secs(20))
                .expect("app-server timeout");
            if msg["id"] != id {
                continue;
            }
            assert!(
                msg.get("error").is_none(),
                "{method} failed with {}",
                msg["error"]["code"]
            );
            if method == "initialize" {
                writeln!(stdin, "{}", json!({"method":"initialized"})).unwrap();
            }
            return msg["result"].clone();
        }
    };
    rpc(
        "initialize",
        json!({"clientInfo":{"name":"halcyon_probe","version":"1"},"capabilities":{"experimentalApi":true}}),
    );
    action(&mut rpc);
    drop(stdin);
    let deadline = Instant::now() + Duration::from_secs(15);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("probe app-server did not stop");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a local Codex executable"]
async fn migrate_synthetic_chat_and_resume_original_id() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST")).and(path("/v1/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_probe\",\"status\":\"completed\",\"output\":[]}}\n\n",
            "text/event-stream")).mount(&upstream).await;
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let config = root.join("config.toml");
    let custom_config = format!("model_provider='custom'\nmodel='example'\n[model_providers.custom]\nname='loopback'\nbase_url='{}/v1'\nwire_api='responses'\n",upstream.uri());
    let custom = custom_config.as_str();
    fs::write(&config, custom).unwrap();
    let mut id = String::new();
    server(root, |rpc| {
        let created = rpc(
            "thread/start",
            json!({"cwd":root,"model":"hcy-demo/example","modelProvider":"halcyon"}),
        );
        id = created["thread"]["id"].as_str().unwrap().to_owned();
        rpc(
            "thread/inject_items",
            json!({"threadId":id,"items":[
                {"type":"message","role":"user","content":[{"type":"input_text","text":"synthetic message"}]},
                {"type":"reasoning","summary":[],"content":[{"type":"reasoning_text","text":"synthetic"}]}
            ]}),
        );
    });
    {
        let conn = rusqlite::Connection::open(root.join(".codex-global-state.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE settings (
                scope TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL,
                PRIMARY KEY (scope, key)
            ) WITHOUT ROWID;",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO settings VALUES ('global', 'local-projects', ?1)",
            [json!([{"id":"p","rootPaths":[root]}]).to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO settings VALUES ('global', 'thread-project-assignments', ?1)",
            [json!({(id.clone()):{"projectId":"p"}}).to_string()],
        )
        .unwrap();
    }
    let mut ar = AutoRepair::load(root);
    let mut info = ModelInfo::load(root).unwrap();
    for next in [
        "model='gpt-5'\nopenai_base_url='http://127.0.0.1:1/v1'\n",
        custom,
    ] {
        fs::write(&config, next).unwrap();
        let source = info.default_provider;
        info = ModelInfo::load(root).unwrap();
        let report = ar
            .enqueue_provider_change(
                root,
                std::slice::from_ref(&id),
                &info.default_provider,
                &info.default_model,
            )
            .unwrap();
        assert_eq!(report.enqueued, 1);
        assert_eq!(ar.queue.items[0].migration_from.as_ref(), Some(&source));
        let before = migration::preview(root, &id, &info).unwrap();
        if source == "halcyon" {
            assert!(before.replay.as_ref().unwrap().reasoning_content > 0);
        }
        let started = Instant::now();
        migration::migrate(root, &id, &source, &info, &|| true).unwrap();
        eprintln!(
            "local migration to {}: {}ms",
            info.default_provider,
            started.elapsed().as_millis()
        );
        let after = migration::preview(root, &id, &info).unwrap();
        assert!(!after.provider_conflict);
        let replay = after.replay.unwrap();
        assert_eq!(replay.messages, before.replay.unwrap().messages);
        assert_eq!(replay.reasoning_content, 0);
        server(root, |rpc| {
            let result = rpc("thread/resume", json!({"threadId":id,"excludeTurns":true}));
            assert!(result["thread"]["id"] == id);
            assert_eq!(result["modelProvider"], info.default_provider);
            assert_eq!(result["model"], info.default_model);
            if info.default_provider == "custom" {
                rpc(
                    "turn/start",
                    json!({"threadId":id,"input":[{"type":"text","text":"probe","text_elements":[]}]}),
                );
                let deadline = Instant::now() + Duration::from_secs(12);
                loop {
                    let requests = tokio::task::block_in_place(|| {
                        tokio::runtime::Handle::current().block_on(upstream.received_requests())
                    })
                    .unwrap();
                    if let Some(request) = requests.iter().find(|r| r.url.path() == "/v1/responses")
                    {
                        let payload: Value = serde_json::from_slice(&request.body).unwrap();
                        let input = payload["input"].as_array().unwrap();
                        assert!(input
                            .iter()
                            .any(|v| v["content"][0]["text"] == "synthetic message"));
                        assert!(input.iter().all(|v| v["type"] != "reasoning"));
                        break;
                    }
                    assert!(Instant::now() < deadline, "mock request missing");
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        });
    }
}
