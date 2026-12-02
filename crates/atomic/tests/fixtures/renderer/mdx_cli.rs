// SPDX-License-Identifier: Apache-2.0

use axum::{Json, Router, routing::post};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::process::Command;

struct Fixture(PathBuf);

impl Fixture {
    fn new(label: &str) -> Self {
        let mut suffix = [0; 8];
        getrandom::fill(&mut suffix).expect("random fixture suffix");
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("mdx-{label}-{:x}", u64::from_ne_bytes(suffix)));
        fs::create_dir_all(root.join("agent")).expect("create fixture agent dir");
        Self(root)
    }

    fn cli(&self, url: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_atomic"));
        command
            .current_dir(self.0.join("agent"))
            .env_clear()
            .env("HOME", &self.0)
            .env("ATOMIC_HOME", self.0.join("state"))
            .env("ATOMIC_MODEL_BASE_URL", url)
            .env("ATOMIC_MODEL", "scripted")
            .args(["run", "weather.mdx"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const WEATHER: &str = include_str!("../../../../../atomal/examples/weather/weather.mdx");
const ANSWER: &str = "The sample weather in Rome is 21 °C and sunny.";

async fn exercise(args: Value, json_output: bool) -> (std::process::Output, Vec<Value>) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let collected = requests.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind scripted model server");
    let url = format!("http://{}", listener.local_addr().expect("listener addr"));
    let app = Router::new().route(
        "/chat/completions",
        post(move |Json(body): Json<Value>| {
            let mut seen = collected.lock().expect("lock collected requests");
            seen.push(body);
            let message = if seen.len() == 1 {
                json!({"role":"assistant","content":null,"tool_calls":[{"id":"lookup","type":"function",
                    "function":{"name":"check_weather","arguments":args.to_string()}}]})
            } else {
                json!({"role":"assistant","content":ANSWER})
            };
            async move { Json(json!({"choices":[{"message":message}]})) }
        }),
    );
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve scripted model");
    });
    let dir = Fixture::new("weather");
    fs::write(dir.0.join("agent/weather.mdx"), WEATHER).expect("write weather.mdx");
    let mut cli = dir.cli(&url);
    if json_output {
        cli.arg("--json");
    }
    let out = tokio::time::timeout(Duration::from_secs(30), cli.output())
        .await
        .expect("CLI timed out")
        .expect("run atomic CLI");
    server.abort();
    let _ = server.await;
    let entries: Vec<_> = fs::read_dir(dir.0.join("agent"))
        .expect("read agent dir")
        .map(|e| e.expect("agent dir entry").file_name())
        .collect();
    assert_eq!(entries, ["weather.mdx"]);
    let seen = requests.lock().expect("lock requests").clone();
    (out, seen)
}

#[tokio::test]
async fn standalone_weather_uses_model_city_in_two_turns() {
    for json_output in [false, true] {
        let (out, requests) = exercise(json!({"city":"Rome"}), json_output).await;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(requests.len(), 2);
        let tool = &requests[0]["tools"][0]["function"];
        assert_eq!(tool["name"], "check_weather");
        assert_eq!(tool["parameters"]["required"], json!(["city"]));
        assert_eq!(tool["parameters"]["properties"]["city"]["type"], "string");
        let reply = requests[1]["messages"]
            .as_array()
            .expect("messages array")
            .iter()
            .find(|m| m["role"] == "tool")
            .expect("tool response");
        assert_eq!(reply["tool_call_id"], "lookup");
        let observation: Value = serde_json::from_str(
            reply["content"]
                .as_str()
                .expect("tool reply content")
                .lines()
                .find(|s| s.starts_with('{'))
                .expect("fenced observation"),
        )
        .expect("parse observation JSON");
        assert_eq!(
            observation,
            json!({"city":"Rome","temperatureC":21,"conditions":"sunny"})
        );
        if json_output {
            let result: Value = serde_json::from_slice(&out.stdout).expect("parse JSON CLI output");
            assert_eq!(result["output"], ANSWER);
            assert_eq!(result["status"], "succeeded");
        } else {
            assert_eq!(
                String::from_utf8(out.stdout)
                    .expect("UTF-8 CLI stdout")
                    .trim_end(),
                ANSWER
            );
        }
    }
}

#[tokio::test]
async fn standalone_weather_refuses_invalid_model_tool_arguments() {
    let (out, requests) = exercise(json!({}), false).await;
    assert!(!out.status.success());
    let error = String::from_utf8(out.stderr).expect("UTF-8 stderr");
    assert!(
        error.contains("invalid arguments for tool check_weather") && error.contains("city"),
        "{error}"
    );
    assert_eq!(requests.len(), 1);
}

#[tokio::test]
async fn standalone_mdx_refuses_a_source_link_loop() {
    let dir = Fixture::new("loop");
    std::os::unix::fs::symlink("weather.mdx", dir.0.join("agent/weather.mdx"))
        .expect("create symlink loop");
    let out = dir
        .cli("http://127.0.0.1:9")
        .output()
        .await
        .expect("run CLI");
    assert!(!out.status.success());
    let err = String::from_utf8(out.stderr).expect("UTF-8 stderr");
    assert!(err.contains("Too many levels of symbolic links"), "{err}");
    assert!(
        !dir.0
            .join("state")
            .try_exists()
            .expect("check state dir absence")
    );
}

#[tokio::test]
async fn standalone_checks_source_type_and_size_before_opening_state() {
    for (case, message) in [
        ("directory", "MDX entry must be a regular file"),
        ("large", "MDX entry exceeds 1 MiB"),
    ] {
        let dir = Fixture::new(case);
        let path = dir.0.join("agent/weather.mdx");
        if case == "directory" {
            fs::create_dir(path).expect("create directory entry");
        } else {
            fs::write(path, vec![b'x'; 1024 * 1024 + 1]).expect("write oversized entry");
        }
        let out = dir
            .cli("http://127.0.0.1:9")
            .output()
            .await
            .expect("run CLI");
        let err = String::from_utf8(out.stderr).expect("UTF-8 stderr");
        assert!(!out.status.success() && err.contains(message), "{err}");
        assert!(
            !dir.0
                .join("state")
                .try_exists()
                .expect("check state dir absence")
        );
    }
}

#[tokio::test]
async fn standalone_renderer_is_limited_to_its_journal_and_renderer_entries() {
    for (method, fields, reason) in [
        ("fold", r#"journal:"another""#, "different journal or epoch"),
        ("append", r#"epoch:0"#, "different journal or epoch"),
        ("claim", "", "renderer cannot call host method claim"),
        (
            "turn",
            r#"key:[{name:process.env.JOURNAL}],agent:{engine:"lite"},reserveTokens:999999"#,
            "exceeds the configured Lite authority",
        ),
        (
            "turn",
            r#"key:[{name:"another"}],agent:{engine:"lite"}"#,
            "exceeds the configured Lite authority",
        ),
        (
            "turn",
            r#"key:[{name:process.env.JOURNAL}],agent:{engine:"lite",model:"other"}"#,
            "exceeds the configured Lite authority",
        ),
        (
            "append",
            r#"entries:[{key:[{name:process.env.JOURNAL}],kind:"turn",payload:{}}]"#,
            "cannot append a host-owned entry",
        ),
        (
            "append",
            r#"entries:[{key:[{name:"another"}],kind:"read",payload:{}}]"#,
            "entry is outside the renderer scope",
        ),
        (
            "turn",
            r#"key:[{name:process.env.JOURNAL}],agent:{engine:"codex"}"#,
            "exceeds the configured Lite authority",
        ),
    ] {
        let dir = Fixture::new("scoped");
        let source = format!(
            "export const attempt = globalThis.__atomicChannel.send({{id:1,method:{method:?},params:{{journal:process.env.JOURNAL,epoch:Number(process.env.EPOCH),{fields}}}}})\n\nWeather.\n"
        );
        fs::write(dir.0.join("agent/weather.mdx"), source).expect("write scoped MDX");
        let out = dir
            .cli("http://127.0.0.1:9")
            .output()
            .await
            .expect("run CLI");
        let stderr = String::from_utf8(out.stderr).expect("UTF-8 stderr");
        assert!(
            !out.status.success() && stderr.contains(reason),
            "{method}: {stderr}"
        );
    }
}

// See the actual process while it is stopped in the host's model call. This
// also distinguishes our filter from one already inherited from a CI container.
#[tokio::test]
async fn standalone_renderer_installs_an_additional_os_filter() {
    let dir = Fixture::new("confined");
    fs::write(dir.0.join("agent/weather.mdx"), WEATHER).expect("write weather.mdx");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind probe listener");
    let mut cli = dir
        .cli(&format!(
            "http://{}",
            listener.local_addr().expect("probe addr")
        ))
        .spawn()
        .expect("spawn atomic CLI");
    let (connection, _) = tokio::time::timeout(Duration::from_secs(20), listener.accept())
        .await
        .expect("wait for model connection")
        .expect("accept model connection");
    let pid = cli.id().expect("running atomic");
    let proc_dir = PathBuf::from(format!("/proc/{pid}"));
    let child = fs::read_dir(proc_dir.join("task"))
        .expect("read /proc task dir")
        .filter_map(Result::ok)
        .flat_map(|task| {
            let children = fs::read_to_string(task.path().join("children")).unwrap_or_default();
            children
                .split_whitespace()
                .map(|p| PathBuf::from(format!("/proc/{p}")))
                .collect::<Vec<_>>()
        })
        .find(|child| {
            fs::read(child.join("cmdline")).ok().is_some_and(|bytes| {
                bytes
                    .split(|b| *b == 0)
                    .any(|arg| arg == atomic_core::renderer_child::CONFINED_CHILD_ARG.as_bytes())
            })
        })
        .expect("confined child is serving the model request");
    let count = |proc: &Path| {
        let status = fs::read_to_string(proc.join("status")).expect("read /proc status");
        status
            .lines()
            .find_map(|l| l.strip_prefix("Seccomp_filters:"))
            .expect("kernel filter count")
            .trim()
            .parse::<u32>()
            .expect("parse Seccomp_filters")
    };
    assert!(
        count(&child) > count(&proc_dir),
        "renderer has only its inherited seccomp filters"
    );
    drop(connection);
    let status = tokio::time::timeout(Duration::from_secs(15), cli.wait())
        .await
        .expect("wait for CLI exit")
        .expect("reap CLI");
    assert!(!status.success(), "the model closed without a response");
}

#[tokio::test]
async fn standalone_host_enforces_its_turn_budget() {
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let received = hits.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind budget listener");
    let url = format!("http://{}", listener.local_addr().expect("budget addr"));
    let app = Router::new().route(
        "/chat/completions",
        post(move || {
            received.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { Json(json!({"choices":[{"message":{"role":"assistant","content":"ok"}}]})) }
        }),
    );
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve budget model");
    });
    let dir = Fixture::new("budget");
    let source = r#"export const turns = await (async () => {
  for (let id = 1; id <= 5; id++) {
    const journal = process.env.JOURNAL;
    __atomicChannel.send({id, method:"turn", params:{journal, epoch:Number(process.env.EPOCH),
      key:[{name:journal},{name:"$turn",id:String(id)}],agent:{engine:"lite",instructions:"Weather"}}});
    await __atomicChannel.receive();
  }
  throw new Error("fifth turn was accepted");
})()

Weather.
"#;
    fs::write(dir.0.join("agent/weather.mdx"), source).expect("write budget MDX");
    let out = dir.cli(&url).output().await.expect("run CLI");
    server.abort();
    let _ = server.await;
    let stderr = String::from_utf8(out.stderr).expect("UTF-8 stderr");
    assert!(
        !out.status.success() && stderr.contains("four-turn budget"),
        "{stderr}"
    );
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 4);
}

#[tokio::test]
async fn standalone_accepts_only_its_recorded_successful_settlement() {
    for (record, reported, error) in [
        ("", "done", "without a journaled root settlement"),
        ("failed", "done", "settlement differs from its journal"),
        ("failed", "failed", "settlement differs from its journal"),
    ] {
        let dir = Fixture::new("settlement");
        let source = format!(
            r#"export const result = await (async () => {{
  const journal = process.env.JOURNAL;
  if ({record:?}) {{
    __atomicChannel.send({{id:1,method:"append",params:{{journal,epoch:Number(process.env.EPOCH),
      entries:[{{key:[{{name:journal}},{{name:"$settle"}}],kind:"settle",payload:{{status:{record:?},output:"sample"}}}}]}}}});
    await __atomicChannel.receive();
  }}
  __atomicChannel.send({{settled:{{status:{reported:?},output:"sample"}}}});
}})()

Weather.
"#
        );
        fs::write(dir.0.join("agent/weather.mdx"), source).expect("write settlement MDX");
        let out = dir
            .cli("http://127.0.0.1:9")
            .output()
            .await
            .expect("run CLI");
        let stderr = String::from_utf8(out.stderr).expect("UTF-8 stderr");
        assert!(!out.status.success() && stderr.contains(error), "{stderr}");
    }
}

#[tokio::test]
async fn standalone_mdx_supports_standard_markdown_formatting() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind markdown listener");
    let url = format!("http://{}", listener.local_addr().expect("markdown addr"));
    let app = Router::new().route(
        "/chat/completions",
        post(|| async {
            Json(json!({"choices":[{"message":{"role":"assistant","content":"Markdown ok"}}]}))
        }),
    );
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve markdown model");
    });
    let dir = Fixture::new("markdown");
    let source =
        "# Heading\n\nUse **bold**, *italic*, `code`, and:\n\n- item one\n- item two\n\n> quoted\n";
    fs::write(dir.0.join("agent/weather.mdx"), source).expect("write markdown MDX");
    let out = tokio::time::timeout(Duration::from_secs(30), dir.cli(&url).output())
        .await
        .expect("CLI timed out")
        .expect("run atomic CLI");
    server.abort();
    let _ = server.await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8(out.stdout)
            .expect("UTF-8 stdout")
            .trim_end(),
        "Markdown ok"
    );
}
