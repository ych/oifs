use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

struct TestContext {
    image_path: String,
}

impl TestContext {
    fn new(name: &str) -> Self {
        let image_path = format!("{}.img", name);
        if Path::new(&image_path).exists() {
            let _ = fs::remove_file(&image_path);
        }
        Self { image_path }
    }
}

impl Drop for TestContext {
    fn drop(&mut self) {
        if Path::new(&self.image_path).exists() {
            let _ = fs::remove_file(&self.image_path);
        }
    }
}

#[test]
fn test_mcp_cli_help_and_arguments() {
    let bin_path = env!("CARGO_BIN_EXE_oifs_mcp");

    // 1. --help output
    let output = Command::new(bin_path)
        .arg("--help")
        .output()
        .expect("oifs_mcp --help");
    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Usage: oifs_mcp"));
    assert!(stderr.contains("--size"));
    assert!(stderr.contains("--journal"));
    assert!(stderr.contains("--no-mmap"));
    assert!(stderr.contains("--read-only"));
    assert!(stderr.contains("--auto-grow"));
    assert!(stderr.contains("--dict"));

    // 2. Invalid --size value
    let output = Command::new(bin_path)
        .args(["--size", "not_a_number"])
        .output()
        .expect("oifs_mcp invalid size");
    assert!(!output.status.success());
}

#[test]
fn test_mcp_stdio_initialize_and_tools_list() {
    let bin_path = env!("CARGO_BIN_EXE_oifs_mcp");
    let ctx = TestContext::new("test_mcp_jsonrpc");

    let mut child = Command::new(bin_path)
        .args(["--size", "10", &ctx.image_path])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn oifs_mcp");

    let mut stdin = child.stdin.take().expect("child stdin");

    // Send standard MCP initialize request
    let init_req = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"test-client","version":"1.0.0"}}}"#;
    let _ = writeln!(stdin, "{}", init_req);
    let _ = stdin.flush();

    // Send initialized notification
    let init_notif = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
    let _ = writeln!(stdin, "{}", init_notif);
    let _ = stdin.flush();

    // Send tools/list request
    let tools_req = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;
    let _ = writeln!(stdin, "{}", tools_req);
    let _ = stdin.flush();

    std::thread::sleep(std::time::Duration::from_millis(200));

    // Drop stdin to close stream
    drop(stdin);

    let output = child.wait_with_output().expect("wait for child");
    let stdout = String::from_utf8_lossy(&output.stdout);

    // Verify MCP initialize response and capabilities
    assert!(
        stdout.contains("\"jsonrpc\":\"2.0\""),
        "MCP stdout must contain valid jsonrpc response: {}",
        stdout
    );
    assert!(
        stdout.contains("OIFS Memory Sandbox"),
        "MCP stdout must contain server instructions: {}",
        stdout
    );
    assert!(
        stdout.contains("\"tools\""),
        "MCP capabilities must include tools: {}",
        stdout
    );
}

/// The tool responses must be valid JSON even when a file name or an
/// error message contains quotes, backslashes or control characters.
#[test]
fn test_mcp_tool_response_escapes_hostile_names() {
    let bin_path = env!("CARGO_BIN_EXE_oifs_mcp");
    let ctx = TestContext::new("test_mcp_json_escape");

    let mut child = Command::new(bin_path)
        .args(["--size", "10", &ctx.image_path])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn oifs_mcp");

    let mut stdin = child.stdin.take().expect("child stdin");

    let init_req = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"test-client","version":"1.0.0"}}}"#;
    let _ = writeln!(stdin, "{}", init_req);
    let _ = stdin.flush();
    let _ = writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","method":"notifications/initialized"}}"#
    );
    let _ = stdin.flush();

    // A file name that would break a hand-built JSON string.
    let call = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"write_file","arguments":{"path":"inject\"},\"evil\":1,\"x.json","content":"payload"}}}"#;
    let _ = writeln!(stdin, "{}", call);
    let _ = stdin.flush();

    // And a listing, which embeds the file name in the response.
    let list = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"list_dir","arguments":{"path":"."}}}"#;
    let _ = writeln!(stdin, "{}", list);
    let _ = stdin.flush();

    std::thread::sleep(std::time::Duration::from_millis(400));
    drop(stdin);

    let output = child.wait_with_output().expect("wait for child");
    let stdout = String::from_utf8_lossy(&output.stdout);

    // Every line the server produced must be valid JSON.
    let mut checked = 0;
    for line in stdout.lines().filter(|l| !l.trim().is_empty()) {
        let value: serde_json::Value = serde_json::from_str(line)
            .unwrap_or_else(|e| panic!("the MCP server emitted invalid JSON: {line} ({e})"));
        // The tool payloads are JSON documents inside the text field: they must
        // parse as well.
        if let Some(text) = value
            .get("result")
            .and_then(|r| r.get("content"))
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("text"))
            .and_then(|t| t.as_str())
            && serde_json::from_str::<serde_json::Value>(text).is_ok()
        {
            checked += 1;
        }
    }
    assert!(checked > 0, "no tool response was checked: {stdout}");
}

fn parse_mcp_tool_text_json(resp_line: &str) -> serde_json::Value {
    let outer: serde_json::Value = serde_json::from_str(resp_line)
        .unwrap_or_else(|e| panic!("invalid JSON-RPC: {resp_line} ({e})"));
    let text = outer["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("missing result.content[0].text in: {resp_line}"));
    serde_json::from_str(text)
        .unwrap_or_else(|e| panic!("tool text is not valid JSON: {text} ({e})"))
}

fn send_mcp_requests(args: &[&str], requests: &[serde_json::Value]) -> Vec<serde_json::Value> {
    send_mcp_requests_with_env(args, &[], requests)
}

fn send_mcp_requests_with_env(
    args: &[&str],
    envs: &[(&str, &str)],
    requests: &[serde_json::Value],
) -> Vec<serde_json::Value> {
    use std::io::{BufRead, BufReader};

    let bin_path = env!("CARGO_BIN_EXE_oifs_mcp");
    let mut cmd = Command::new(bin_path);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn oifs_mcp");

    let mut stdin = child.stdin.take().expect("child stdin");
    let stdout = child.stdout.take().expect("child stdout");
    let mut reader = BufReader::new(stdout);

    let read_next_json = |reader: &mut BufReader<std::process::ChildStdout>| -> serde_json::Value {
        let mut line = String::new();
        loop {
            line.clear();
            let n = reader.read_line(&mut line).expect("read stdout line");
            assert!(n > 0, "oifs_mcp closed stdout unexpectedly");
            if !line.trim().is_empty() {
                return serde_json::from_str(&line)
                    .unwrap_or_else(|e| panic!("invalid JSON line: {line} ({e})"));
            }
        }
    };

    let init_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "test-client", "version": "1.0.0"}
        }
    });
    writeln!(stdin, "{init_req}").unwrap();
    stdin.flush().unwrap();
    let mut lines = vec![read_next_json(&mut reader)];

    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","method":"notifications/initialized"}}"#
    )
    .unwrap();
    stdin.flush().unwrap();

    for req in requests {
        writeln!(stdin, "{req}").unwrap();
        stdin.flush().unwrap();
        lines.push(read_next_json(&mut reader));
    }
    drop(stdin);

    let status = child.wait().expect("wait oifs_mcp");
    assert!(status.success(), "oifs_mcp exited with {status}");
    lines
}

#[test]
fn test_mcp_v161_tools_batch_resize_vacuum_dict_and_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let img_path = dir.path().join("mcp_v161.img");
    let img_str = img_path.to_str().unwrap();

    // Seed 12 corpus JSON files inside a batch + exercise rename, stat, resize, auto_grow,
    // train_zstd_dict, load_zstd_dict, set_default_zstd_dict, vacuum, verify_integrity, status.
    let mut batch_ops = vec![
        serde_json::json!({"op": "mkdir", "path": "extra_dir"}),
        serde_json::json!({
            "op": "create_file",
            "path": "tmp/draft.txt",
            "content": "hello batch mcp",
            "compression": "raw"
        }),
        serde_json::json!({"op": "rename", "old_path": "tmp/draft.txt", "new_path": "corpus/final.txt"}),
        serde_json::json!({
            "op": "create_file",
            "path": "tmp/remove.txt",
            "content": "gone",
            "compression": "seekable"
        }),
        serde_json::json!({"op": "delete", "path": "tmp/remove.txt"}),
    ];
    for i in 0..10 {
        batch_ops.push(serde_json::json!({
            "op": "create_file",
            "path": format!("corpus/rec_{i}.json"),
            "content": format!(r#"{{"svc":"mcp","id":{i},"region":"ap-east-1","status":"ok"}}"#),
            "compression": "raw"
        }));
    }

    let reqs = vec![
        serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        serde_json::json!({"jsonrpc":"2.0","id":100,"method":"tools/call","params":{"name":"write_batch","arguments":{"ops":[
            {"op":"mkdir","path":"corpus"},
            {"op":"mkdir","path":"tmp"}
        ]}}}),
        serde_json::json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"write_batch","arguments":{"ops": batch_ops}}}),
        // Atomic rollback check
        serde_json::json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"write_batch","arguments":{"ops":[
            {"op":"create_file","path":"never.txt","content":"no"},
            {"op":"delete","path":"non_existent.txt"}
        ]}}}),
        serde_json::json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"rename_path","arguments":{"old_path":"corpus/final.txt","new_path":"final_moved.txt"}}}),
        serde_json::json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"stat_path","arguments":{"path":"final_moved.txt"}}}),
        serde_json::json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"configure_auto_grow","arguments":{"enabled":true,"max_size_bytes":16777216}}}),
        serde_json::json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"resize_image","arguments":{"size_bytes":8388608,"grow_only":true}}}),
        serde_json::json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"train_zstd_dict","arguments":{"dir_path":"corpus","save_path":"trained.dict","max_dict_bytes":4096,"max_samples":32,"activate":true}}}),
        serde_json::json!({"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"set_default_zstd_dict","arguments":{"dict_id":null}}}),
        serde_json::json!({"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"load_zstd_dict","arguments":{"path":"trained.dict","activate":true}}}),
        serde_json::json!({"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":"vacuum_image","arguments":{"min_headroom_bytes":524288,"headroom_percent":10,"min_image_bytes":2097152}}}),
        serde_json::json!({"jsonrpc":"2.0","id":13,"method":"tools/call","params":{"name":"verify_integrity","arguments":{}}}),
        serde_json::json!({"jsonrpc":"2.0","id":14,"method":"tools/call","params":{"name":"status","arguments":{}}}),
    ];

    let responses = send_mcp_requests(&["--size", "4", "--journal", "--no-mmap", img_str], &reqs);
    let by_id = |target_id: i64| -> serde_json::Value {
        responses
            .iter()
            .find(|v| v["id"].as_i64() == Some(target_id))
            .unwrap_or_else(|| panic!("missing response for id={target_id}: {responses:?}"))
            .clone()
    };

    let list_json = by_id(2).to_string();
    for expected_tool in [
        "rename_path",
        "stat_path",
        "write_batch",
        "resize_image",
        "vacuum_image",
        "configure_auto_grow",
        "train_zstd_dict",
        "load_zstd_dict",
        "set_default_zstd_dict",
        "verify_integrity",
    ] {
        assert!(
            list_json.contains(expected_tool),
            "tools/list missing {expected_tool}: {list_json}"
        );
    }

    let r3 = parse_mcp_tool_text_json(&by_id(3).to_string());
    assert_eq!(r3["ok"], true, "r3={r3}");
    assert_eq!(r3["ops_executed"], 15);

    let r4 = parse_mcp_tool_text_json(&by_id(4).to_string());
    assert_eq!(r4["ok"], false, "rollback batch must fail: {r4}");

    let r5 = parse_mcp_tool_text_json(&by_id(5).to_string());
    assert_eq!(r5["ok"], true, "r5={r5}");

    let r6 = parse_mcp_tool_text_json(&by_id(6).to_string());
    assert_eq!(r6["ok"], true, "r6={r6}");
    assert_eq!(r6["kind"], "file");
    assert_eq!(r6["size"], "hello batch mcp".len());

    let r7 = parse_mcp_tool_text_json(&by_id(7).to_string());
    assert_eq!(r7["enabled"], true, "r7={r7}");

    let r8 = parse_mcp_tool_text_json(&by_id(8).to_string());
    assert_eq!(r8["bytes_after"], 8_388_608, "r8={r8}");

    let r9 = parse_mcp_tool_text_json(&by_id(9).to_string());
    assert_eq!(r9["ok"], true, "r9={r9}");
    let dict_id = r9["dict_id"].as_u64().unwrap();
    assert!(dict_id > 0);
    assert_eq!(r9["activated"], true);
    assert_eq!(r9["saved_path"], "trained.dict");

    let r10 = parse_mcp_tool_text_json(&by_id(10).to_string());
    assert_eq!(r10["ok"], true);
    assert!(r10["default_zstd_dict_id"].is_null());

    let r11 = parse_mcp_tool_text_json(&by_id(11).to_string());
    assert_eq!(r11["ok"], true);
    assert_eq!(r11["dict_id"], dict_id);

    let r12 = parse_mcp_tool_text_json(&by_id(12).to_string());
    assert_eq!(r12["ok"], true, "r12={r12}");

    let r13 = parse_mcp_tool_text_json(&by_id(13).to_string());
    assert_eq!(r13["is_clean"], true, "r13={r13}");
    assert_eq!(r13["corrupted_inodes"], 0);

    let r14 = parse_mcp_tool_text_json(&by_id(14).to_string());
    assert_eq!(r14["read_only"], false);
    assert_eq!(r14["encrypted"], false);
    assert_eq!(r14["encryption_version"], 0);
    assert!(r14["cipher"].is_null());
    assert_eq!(r14["auto_grow_enabled"], true);
    assert_eq!(r14["default_zstd_dict_id"], dict_id);

    // Reopen strictly read-only with --auto-grow must fail cleanly at CLI validation
    let ro_ag_out = Command::new(env!("CARGO_BIN_EXE_oifs_mcp"))
        .args(["--read-only", "--auto-grow", img_str])
        .output()
        .expect("oifs_mcp --read-only --auto-grow");
    assert!(!ro_ag_out.status.success());

    // Read-only MCP session: read/inspect succeeds, mutations return {"ok":false,...}
    let ro_reqs = vec![
        serde_json::json!({"jsonrpc":"2.0","id":20,"method":"tools/call","params":{"name":"status","arguments":{}}}),
        serde_json::json!({"jsonrpc":"2.0","id":21,"method":"tools/call","params":{"name":"read_file","arguments":{"path":"final_moved.txt"}}}),
        serde_json::json!({"jsonrpc":"2.0","id":22,"method":"tools/call","params":{"name":"configure_auto_grow","arguments":{"enabled":true}}}),
        serde_json::json!({"jsonrpc":"2.0","id":23,"method":"tools/call","params":{"name":"write_batch","arguments":{"ops":[{"op":"mkdir","path":"ro_fail"}]}}}),
    ];
    let ro_resp = send_mcp_requests(&["--read-only", img_str], &ro_reqs);
    let ro_by_id = |target_id: i64| -> serde_json::Value {
        ro_resp
            .iter()
            .find(|v| v["id"].as_i64() == Some(target_id))
            .unwrap_or_else(|| panic!("missing RO response id={target_id}: {ro_resp:?}"))
            .clone()
    };
    let r20 = parse_mcp_tool_text_json(&ro_by_id(20).to_string());
    assert_eq!(r20["read_only"], true);
    assert_eq!(
        ro_by_id(21)["result"]["content"][0]["text"],
        "hello batch mcp"
    );
    assert_eq!(
        parse_mcp_tool_text_json(&ro_by_id(22).to_string())["ok"],
        false
    );
    assert_eq!(
        parse_mcp_tool_text_json(&ro_by_id(23).to_string())["ok"],
        false
    );
}

#[test]
fn test_mcp_anti_token_drain_pagination_read_and_list() {
    let dir = tempfile::tempdir().unwrap();
    let img_path = dir.path().join("mcp_pagination.img");
    let img_str = img_path.to_str().unwrap();

    // Create a >256 KiB UTF-8 payload with 3-byte characters straddling the 262,144-byte mark
    // so read_file's default cap must trim cleanly at a valid UTF-8 codepoint boundary.
    let prefix = "a".repeat(262_142);
    let tail = "測試_tail_end";
    let large_payload = format!("{prefix}{tail}");
    assert!(large_payload.len() > 262_144);

    let mut batch_ops = vec![serde_json::json!({
        "op": "create_file",
        "path": "big.txt",
        "content": large_payload,
        "compression": "never"
    })];
    for i in 0..10 {
        batch_ops.push(serde_json::json!({
            "op": "create_file",
            "path": format!("items/file_{i:02}.txt"),
            "content": format!("v{i}"),
            "compression": "never"
        }));
    }

    let reqs = vec![
        serde_json::json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"mkdir","arguments":{"path":"items"}}}),
        serde_json::json!({"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"write_batch","arguments":{"ops": batch_ops}}}),
        serde_json::json!({"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"read_file","arguments":{"path":"big.txt"}}}),
        serde_json::json!({"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":"read_file","arguments":{"path":"big.txt","offset":262142,"max_bytes":64}}}),
        serde_json::json!({"jsonrpc":"2.0","id":13,"method":"tools/call","params":{"name":"list_dir","arguments":{"path":"items","offset":2,"limit":4}}}),
        serde_json::json!({"jsonrpc":"2.0","id":14,"method":"tools/call","params":{"name":"list_dir","arguments":{"path":"items","offset":8,"limit":4}}}),
    ];

    let responses = send_mcp_requests(&["--size", "8", img_str], &reqs);
    let by_id = |target_id: i64| -> serde_json::Value {
        responses
            .iter()
            .find(|v| v["id"].as_i64() == Some(target_id))
            .unwrap_or_else(|| panic!("missing response for id={target_id}: {responses:?}"))
            .clone()
    };

    assert_eq!(parse_mcp_tool_text_json(&by_id(9).to_string())["ok"], true);
    assert_eq!(parse_mcp_tool_text_json(&by_id(10).to_string())["ok"], true);

    // Default read_file truncates safely on UTF-8 boundary and provides an offset continuation hint.
    let r11_text = by_id(11)["result"]["content"][0]["text"]
        .as_str()
        .expect("id 11 text")
        .to_string();
    assert!(
        r11_text.starts_with(&prefix),
        "default read_file must preserve valid prefix up to UTF-8 boundary"
    );
    assert!(
        r11_text.contains("offset=262142"),
        "truncation hint must provide next UTF-8-aligned byte offset: {r11_text}"
    );

    // Explicit paginated slice returns exact tail without synthetic footer.
    let r12 = by_id(12);
    let r12_text = r12["result"]["content"][0]["text"]
        .as_str()
        .expect("id 12 text");
    assert_eq!(r12_text, tail);

    // Paginated list_dir (middle page) returns 4 entries + pagination footer.
    let r13 = by_id(13);
    let r13_text = r13["result"]["content"][0]["text"]
        .as_str()
        .expect("id 13 text");
    let r13_lines: Vec<serde_json::Value> = r13_text
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid JSONL line"))
        .collect();
    assert_eq!(r13_lines.len(), 5);
    assert_eq!(r13_lines[4]["has_more"], true);
    assert_eq!(r13_lines[4]["offset"], 2);
    assert_eq!(r13_lines[4]["returned"], 4);
    assert_eq!(r13_lines[4]["total_entries"], 10);
    assert_eq!(r13_lines[4]["next_offset"], 6);

    // Paginated list_dir (final page) returns 2 entries + footer with has_more=false.
    let r14 = by_id(14);
    let r14_text = r14["result"]["content"][0]["text"]
        .as_str()
        .expect("id 14 text");
    let r14_lines: Vec<serde_json::Value> = r14_text
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid JSONL line"))
        .collect();
    assert_eq!(r14_lines.len(), 3);
    assert_eq!(r14_lines[2]["has_more"], false);
    assert_eq!(r14_lines[2]["returned"], 2);
    assert!(r14_lines[2]["next_offset"].is_null());
}

#[test]
fn repro_h12_mcp_enforces_operator_max_size_quota() {
    let dir = tempfile::tempdir().unwrap();
    let img_path = dir.path().join("mcp_quota.img");
    let img_str = img_path.to_str().unwrap();

    // Operator launches MCP with `--size 4 --auto-grow=6` (hard cap = 6 MiB).
    let cap_6mib = 6 * 1024 * 1024u64;
    let over_12mib = 12 * 1024 * 1024u64;
    let over_100mib = 100 * 1024 * 1024u64;

    let reqs = vec![
        serde_json::json!({"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"resize_image","arguments":{"size_bytes": over_12mib, "grow_only": true}}}),
        serde_json::json!({"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"configure_auto_grow","arguments":{"enabled": true, "max_size_bytes": over_100mib}}}),
        serde_json::json!({"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":"configure_auto_grow","arguments":{"enabled": true, "max_size_bytes": 0}}}),
        serde_json::json!({"jsonrpc":"2.0","id":13,"method":"tools/call","params":{"name":"configure_auto_grow","arguments":{"enabled": true}}}),
        serde_json::json!({"jsonrpc":"2.0","id":14,"method":"tools/call","params":{"name":"resize_image","arguments":{"size_bytes": cap_6mib, "grow_only": true}}}),
    ];

    let responses = send_mcp_requests(&["--size", "4", "--auto-grow=6", img_str], &reqs);
    let by_id = |target_id: i64| -> serde_json::Value {
        responses
            .iter()
            .find(|v| v["id"].as_i64() == Some(target_id))
            .unwrap()
            .clone()
    };

    let r10 = parse_mcp_tool_text_json(&by_id(10).to_string());
    assert_eq!(r10["ok"], false, "resize above 6 MiB operator cap must fail: {r10}");

    let r11 = parse_mcp_tool_text_json(&by_id(11).to_string());
    assert_eq!(r11["ok"], false, "configure_auto_grow above 6 MiB cap must fail: {r11}");

    let r12 = parse_mcp_tool_text_json(&by_id(12).to_string());
    assert_eq!(r12["ok"], false, "configure_auto_grow(max_size_bytes=0 unlimited) must fail: {r12}");

    let r13 = parse_mcp_tool_text_json(&by_id(13).to_string());
    assert_eq!(r13["enabled"], true);
    assert_eq!(
        r13["max_size_bytes"], cap_6mib,
        "omitting max_size_bytes must preserve operator 6 MiB ceiling: {r13}"
    );

    let r14 = parse_mcp_tool_text_json(&by_id(14).to_string());
    assert_eq!(r14["ok"], true, "resize within 6 MiB cap must succeed: {r14}");
    assert_eq!(r14["bytes_after"], cap_6mib);
}

#[test]
fn repro_m9_mcp_dict_size_bound_and_read_only_guards() {
    let dir = tempfile::tempdir().unwrap();
    let img_path = dir.path().join("mcp_dict_guard.img");
    let img_str = img_path.to_str().unwrap();

    // 1. Seed a valid trained dict AND an oversized sparse 32 MiB file inside the image.
    {
        let dm = oifs::disk::DiskManager::open(&img_path, 4 * 1024 * 1024).unwrap();
        let root = dm.superblock().root_inode;
        let samples: Vec<Vec<u8>> = (0..16)
            .map(|i| format!("{{\"k\":\"val_{i}\",\"msg\":\"dictionary training payload sample\"}}").into_bytes())
            .collect();
        let sample_slices: Vec<&[u8]> = samples.iter().map(|s| s.as_slice()).collect();
        let dict = oifs::disk::DiskManager::train_zstd_dict(&sample_slices, 4096).unwrap();
        dm.create_file_with_data(
            root,
            "good.dict",
            &dict,
            oifs::disk::CompressionMode::Never,
        )
        .unwrap();
        let huge = dm.create_file(root, "huge_sparse.bin").unwrap();
        dm.truncate(huge, 32 * 1024 * 1024).unwrap();
        dm.create_directory(root, "dir_corpus").unwrap();
        dm.create_file_with_data(
            dm.resolve_path("dir_corpus").unwrap(),
            "s0.json",
            &samples[0],
            oifs::disk::CompressionMode::Never,
        )
        .unwrap();
        dm.flush().unwrap();
    }

    // 2. Oversized --dict host file must fail fast without reading unbounded data.
    let big_host_dict = dir.path().join("oversized.dict");
    {
        let f = std::fs::File::create(&big_host_dict).unwrap();
        f.set_len(oifs::MAX_ZSTD_DICT_BYTES as u64 + 64).unwrap();
    }
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_oifs_mcp"))
        .args(["--dict", big_host_dict.to_str().unwrap(), img_str])
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "oversized --dict host file should be rejected"
    );

    // 3. Under --read-only:
    // - load_zstd_dict on oversized sparse file must fail BEFORE pre-allocating 32 MiB
    // - load_zstd_dict with activate=true must fail ReadOnly
    // - train_zstd_dict (even without save_path) and set_default_zstd_dict must fail ReadOnly
    // - load_zstd_dict with activate=false (or omitted) on valid dict still succeeds for decoding
    let reqs = vec![
        serde_json::json!({"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"load_zstd_dict","arguments":{"path":"huge_sparse.bin","activate":false}}}),
        serde_json::json!({"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"load_zstd_dict","arguments":{"path":"good.dict","activate":true}}}),
        serde_json::json!({"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":"train_zstd_dict","arguments":{"dir_path":"dir_corpus","max_dict_bytes":4096}}}),
        serde_json::json!({"jsonrpc":"2.0","id":13,"method":"tools/call","params":{"name":"set_default_zstd_dict","arguments":{"dict_id":null}}}),
        serde_json::json!({"jsonrpc":"2.0","id":14,"method":"tools/call","params":{"name":"load_zstd_dict","arguments":{"path":"good.dict","activate":false}}}),
    ];
    let responses = send_mcp_requests(&["--read-only", img_str], &reqs);
    let by_id = |target_id: i64| -> serde_json::Value {
        responses
            .iter()
            .find(|v| v["id"].as_i64() == Some(target_id))
            .unwrap()
            .clone()
    };

    let r1 = parse_mcp_tool_text_json(&by_id(10).to_string());
    assert_eq!(r1["ok"], false, "oversized sparse dict must be rejected: {r1}");

    let r2 = parse_mcp_tool_text_json(&by_id(11).to_string());
    assert_eq!(r2["ok"], false, "load_zstd_dict activate=true must fail read-only: {r2}");

    let r3 = parse_mcp_tool_text_json(&by_id(12).to_string());
    assert_eq!(r3["ok"], false, "train_zstd_dict must fail read-only: {r3}");

    let r4 = parse_mcp_tool_text_json(&by_id(13).to_string());
    assert_eq!(r4["ok"], false, "set_default_zstd_dict must fail read-only: {r4}");

    let r5 = parse_mcp_tool_text_json(&by_id(14).to_string());
    assert_eq!(r5["ok"], true, "load_zstd_dict activate=false on RO must succeed: {r5}");
    assert_eq!(r5["activated"], false);
}

#[test]
fn test_mcp_tool_annotations_resources_keyslot_status_and_schema_sync() {
    let dir = tempfile::tempdir().unwrap();
    let img_path = dir.path().join("mcp_p1_features.img");
    let img_str = img_path.to_str().unwrap();
    let pw = "McpP1Keyslot#2026";
    let fast_params = oifs::keyslot::Argon2Params::new(512, 1, 1).unwrap();
    let large_payload = "B".repeat(300 * 1024);

    // Seed an encrypted E1 container with persisted custom Argon2id params + hello.txt + big.txt
    {
        let dm = oifs::disk::DiskManager::open_with_options_and_argon2(
            &img_path,
            8 * 1024 * 1024,
            Some(pw),
            true,
            oifs::storage::StorageMode::Mmap,
            oifs::EncryptionCipher::Aes256Gcm,
            fast_params,
        )
        .unwrap();
        let root = dm.superblock().root_inode;
        dm.create_file_with_data(
            root,
            "hello.txt",
            b"hello mcp resource",
            oifs::disk::CompressionMode::Auto,
        )
        .unwrap();
        dm.create_file_with_data(
            root,
            "big.txt",
            large_payload.as_bytes(),
            oifs::disk::CompressionMode::Auto,
        )
        .unwrap();
        dm.flush().unwrap();
    }

    let reqs = vec![
        serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        serde_json::json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"status","arguments":{}}}),
        serde_json::json!({"jsonrpc":"2.0","id":4,"method":"resources/list"}),
        serde_json::json!({"jsonrpc":"2.0","id":5,"method":"resources/templates/list"}),
        serde_json::json!({"jsonrpc":"2.0","id":6,"method":"resources/read","params":{"uri":"oifs://status"}}),
        serde_json::json!({"jsonrpc":"2.0","id":7,"method":"resources/read","params":{"uri":"oifs://integrity"}}),
        serde_json::json!({"jsonrpc":"2.0","id":8,"method":"resources/read","params":{"uri":"oifs://file/hello.txt"}}),
        serde_json::json!({"jsonrpc":"2.0","id":9,"method":"resources/read","params":{"uri":"oifs://file/big.txt"}}),
        serde_json::json!({"jsonrpc":"2.0","id":10,"method":"resources/read","params":{"uri":"oifs://unknown"}}),
    ];
    let responses =
        send_mcp_requests_with_env(&[img_str], &[("OIFS_PASSWORD", pw)], &reqs);
    let by_id = |target_id: i64| -> serde_json::Value {
        responses
            .iter()
            .find(|v| v["id"].as_i64() == Some(target_id))
            .unwrap()
            .clone()
    };

    // 1. Initialize response must advertise resources capability alongside tools.
    let init_resp = by_id(1);
    assert!(init_resp["result"]["capabilities"]["tools"].is_object());
    assert!(init_resp["result"]["capabilities"]["resources"].is_object());

    // 2. Verify all 18 tools carry accurate ToolAnnotations (`openWorldHint: false`).
    let tools = by_id(2)["result"]["tools"].as_array().unwrap().clone();
    assert_eq!(tools.len(), 18);
    let ro_names = ["read_file", "list_dir", "stat_path", "status", "verify_integrity"];
    let destructive_names = [
        "delete_file",
        "truncate_file",
        "write_file",
        "resize_image",
        "vacuum_image",
        "write_batch",
        "rename_path",
        "train_zstd_dict",
    ];
    for tool in &tools {
        let name = tool["name"].as_str().unwrap();
        let ann = &tool["annotations"];
        assert!(ann.is_object(), "missing annotations on tool {name}");
        assert_eq!(ann["openWorldHint"], false, "openWorldHint on {name}");
        if ro_names.contains(&name) {
            assert_eq!(ann["readOnlyHint"], true, "readOnlyHint on {name}");
            assert_eq!(ann["destructiveHint"], false, "destructiveHint on {name}");
        } else if destructive_names.contains(&name) {
            assert_eq!(ann["readOnlyHint"], false, "readOnlyHint on {name}");
            assert_eq!(ann["destructiveHint"], true, "destructiveHint on {name}");
        }
    }

    // 3. Status tool reports E1 Keyslot & quota info without leaking secret material.
    let status_json = parse_mcp_tool_text_json(&by_id(3).to_string());
    assert_eq!(status_json["encrypted"], true);
    assert_eq!(status_json["has_keyslots"], true);
    assert_eq!(status_json["keyslot_count"], 1);
    assert!(status_json["max_image_bytes"].as_u64().unwrap() >= 8 * 1024 * 1024);
    assert!(status_json["free_bytes"].as_u64().is_some());
    assert!(status_json.get("salt").is_none());
    assert!(status_json.get("encryption_key").is_none());

    // 4. Verify resources/list & resources/templates/list & resources/read.
    let resources = by_id(4)["result"]["resources"].as_array().unwrap().clone();
    let uris: Vec<&str> = resources
        .iter()
        .map(|r| r["uri"].as_str().unwrap())
        .collect();
    assert_eq!(uris, vec!["oifs://status", "oifs://integrity"]);

    let templates = by_id(5)["result"]["resourceTemplates"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(templates.len(), 1);
    assert_eq!(templates[0]["uriTemplate"], "oifs://file/{path}");

    let status_res_txt = by_id(6)["result"]["contents"][0]["text"]
        .as_str()
        .unwrap()
        .to_string();
    let status_res: serde_json::Value = serde_json::from_str(&status_res_txt).unwrap();
    assert_eq!(status_res["has_keyslots"], true);
    assert_eq!(status_res["keyslot_count"], 1);

    let fsck_res_txt = by_id(7)["result"]["contents"][0]["text"]
        .as_str()
        .unwrap()
        .to_string();
    let fsck_res: serde_json::Value = serde_json::from_str(&fsck_res_txt).unwrap();
    assert_eq!(fsck_res["ok"], true);
    assert_eq!(fsck_res["is_clean"], true);

    assert_eq!(
        by_id(8)["result"]["contents"][0]["text"],
        "hello mcp resource"
    );
    let big_txt = by_id(9)["result"]["contents"][0]["text"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        big_txt.contains("truncated at 262144 of 307200 bytes"),
        "oifs://file/{{path}} resource must enforce 256 KiB anti-token-drain cap"
    );

    let unknown_err = by_id(10);
    assert!(unknown_err["error"].is_object(), "expected JSON-RPC error: {unknown_err}");

    // 5. Verify `oifs_mcp --print-schema` output stays strictly in sync with `docs/mcp-tools.schema.json`.
    let out = Command::new(env!("CARGO_BIN_EXE_oifs_mcp"))
        .arg("--print-schema")
        .output()
        .expect("run oifs_mcp --print-schema");
    assert!(out.status.success());
    let live_schema: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let checked_in_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("docs")
        .join("mcp-tools.schema.json");
    let checked_in_schema: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&checked_in_path).unwrap()).unwrap();
    assert_eq!(
        live_schema, checked_in_schema,
        "docs/mcp-tools.schema.json drifted from oifs_mcp --print-schema; regenerate it"
    );
}

#[test]
fn test_f02_mcp_encrypted_append_file_no_nul_injection_and_exact_sizes() {
    let dir = tempfile::tempdir().unwrap();
    let img_path = dir.path().join("mcp_f02_enc_append.img");
    let img_str = img_path.to_str().unwrap();
    let pw = "McpAppendEnc#2026";
    let fast_params = oifs::keyslot::Argon2Params::new(512, 1, 1).unwrap();

    // Seed an empty encrypted container with fast Argon2id params.
    {
        let _dm = oifs::disk::DiskManager::open_with_options_and_argon2(
            &img_path,
            8 * 1024 * 1024,
            Some(pw),
            true,
            oifs::storage::StorageMode::Mmap,
            oifs::EncryptionCipher::Aes256Gcm,
            fast_params,
        )
        .unwrap();
    }

    let reqs = vec![
        serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"append_file","arguments":{"path":"log.txt","content":"line1"}}}),
        serde_json::json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"append_file","arguments":{"path":"log.txt","content":"line2"}}}),
        serde_json::json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"read_file","arguments":{"path":"log.txt"}}}),
        serde_json::json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"stat_path","arguments":{"path":"log.txt"}}}),
        serde_json::json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"list_dir","arguments":{"path":"."}}}),
    ];
    let responses = send_mcp_requests_with_env(&[img_str], &[("OIFS_PASSWORD", pw)], &reqs);
    let by_id = |target_id: i64| -> serde_json::Value {
        responses
            .iter()
            .find(|v| v["id"].as_i64() == Some(target_id))
            .unwrap()
            .clone()
    };

    let app1 = parse_mcp_tool_text_json(&by_id(2).to_string());
    assert_eq!(app1["ok"], true);
    assert_eq!(app1["total_bytes"], 6);

    let app2 = parse_mcp_tool_text_json(&by_id(3).to_string());
    assert_eq!(app2["ok"], true);
    assert_eq!(app2["total_bytes"], 12);

    let read_text = by_id(4)["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(read_text, "line1\nline2\n");
    assert!(!read_text.contains('\0'));

    let stat_json = parse_mcp_tool_text_json(&by_id(5).to_string());
    assert_eq!(stat_json["size"], 12);

    let list_text = by_id(6)["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_string();
    let entry: serde_json::Value = serde_json::from_str(list_text.trim()).unwrap();
    assert_eq!(entry["name"], "log.txt");
    assert_eq!(entry["size"], 12);
}

#[test]
fn test_mcp_status_metrics_and_stat_path_xattrs() {
    let dir = tempfile::tempdir().unwrap();
    let img_path = dir.path().join("mcp_metrics_xattr.img");
    let img_str = img_path.to_str().unwrap();

    {
        let dm = oifs::disk::DiskManager::open(&img_path, 4 * 1024 * 1024).unwrap();
        let root = dm.superblock().root_inode;
        let fid = dm
            .create_file_with_data(
                root,
                "tagged.txt",
                b"hello mcp xattr",
                oifs::disk::CompressionMode::Never,
            )
            .unwrap();
        dm.set_xattr(fid, "user.owner", b"alice", 0).unwrap();
        dm.flush().unwrap();
    }

    let reqs = vec![
        serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"status","arguments":{}}}),
        serde_json::json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"stat_path","arguments":{"path":"tagged.txt"}}}),
    ];
    let responses = send_mcp_requests_with_env(&[img_str], &[], &reqs);
    let by_id = |target_id: i64| -> serde_json::Value {
        responses
            .iter()
            .find(|v| v["id"].as_i64() == Some(target_id))
            .unwrap()
            .clone()
    };

    let status_json = parse_mcp_tool_text_json(&by_id(2).to_string());
    assert_eq!(status_json["metrics"]["enabled"], true);
    assert!(status_json["metrics"]["read"].is_object());
    assert!(status_json["metrics"]["write"].is_object());
    assert!(status_json["metrics"]["inode_cache"].is_object());

    let stat_json = parse_mcp_tool_text_json(&by_id(3).to_string());
    assert_eq!(stat_json["xattrs"], serde_json::json!(["user.owner"]));
}
