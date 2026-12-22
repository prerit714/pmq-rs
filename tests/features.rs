#![cfg(unix)]
//! Everything a request can ask for and everything the operator can do,
//! checked against a real daemon.

mod common;

use std::fs;
use std::io::Cursor;
use std::time::{Duration, Instant};

use common::*;
use pmq_rs::logging::Logger;
use pmq_rs::protocol::{Action, Status};
use serde_json::{Value, json};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn long_output_keeps_its_head_and_its_tail() {
    let daemon = start().await;
    daemon.send(json!({"id": "long", "cmd": "i=0; while [ $i -lt 2000 ]; do echo \"line $i\"; i=$((i+1)); done", "max_output": 400}));
    let result = daemon.result("long").await;
    assert_eq!(result.status, Status::Done);
    assert!(result.truncated);
    assert!(result.output.len() <= 400, "{}", result.output.len());
    assert!(result.output.starts_with("line 0\nline 1\n"));
    assert!(result.output.ends_with("line 1999\n"));
    assert!(result.output.contains("bytes dropped here; full output in jobs/long.log]"));
    let log = fs::read_to_string(daemon.path("jobs/long.log")).unwrap();
    assert_eq!(log.lines().count(), 2000);
    assert_eq!(result.output_bytes, log.len() as u64);
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_result_line_is_bounded_by_default() {
    let daemon = start().await;
    daemon.send(json!({"id": "big", "cmd": "head -c 300000 /dev/zero | tr '\\0' 'x'"}));
    let result = daemon.result("big").await;
    assert!(result.truncated);
    assert!(result.output.len() <= 64 << 10);
    assert_eq!(result.output_bytes, 300_000);
    assert_eq!(fs::metadata(daemon.path("jobs/big.log")).unwrap().len(), 300_000);
    // A request cannot ask for more than the daemon allows.
    daemon.send(json!({"id": "greedy", "cmd": "head -c 3000000 /dev/zero | tr '\\0' 'x'", "max_output": 999_999_999}));
    let result = daemon.result("greedy").await;
    assert!(result.truncated && result.output.len() <= 1 << 20, "{}", result.output.len());
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_output_file_is_capped() {
    let daemon = start_with(|config| config.max_log = 1000).await;
    daemon.send(json!({"id": "big", "cmd": "head -c 50000 /dev/zero | tr '\\0' 'x'; echo end"}));
    let result = daemon.result("big").await;
    assert_eq!(result.output_bytes, 50_004);
    assert_eq!(fs::metadata(daemon.path("jobs/big.log")).unwrap().len(), 1000);
    assert!(result.output.ends_with("end\n"));
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_output_file_grows_while_the_command_runs() {
    let mut daemon = start().await;
    daemon.send(json!({"id": "slow", "cmd": "echo first; sleep 1; echo second"}));
    daemon.until("slow", Status::Started).await;
    let log = daemon.path("jobs/slow.log");
    eventually("the first line is in the file", || fs::read_to_string(&log).is_ok_and(|text| text == "first\n")).await;
    assert!(!daemon.path("jobs/slow.json").exists());
    assert_eq!(daemon.result("slow").await.output, "first\nsecond\n");
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_id_can_write_outside_the_jobs_folder() {
    let daemon = start().await;
    let hostile = ["../../escaped", "/abs/path", "a/b", "..", "UPPER", "nul", "with space", "naïve", "x\ny"];
    for id in hostile {
        daemon.send(json!({"id": id, "cmd": "echo out"}));
    }
    for id in hostile {
        let result = daemon.result(id).await;
        assert_eq!(result.status, Status::Done, "{id:?}");
        assert!(result.output_file.starts_with("jobs/_h_"), "{id:?}: {}", result.output_file);
        assert!(daemon.path(&result.output_file).is_file());
    }
    let mut outside: Vec<String> = fs::read_dir(daemon.root.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    outside.sort();
    assert_eq!(outside, [".pmq"]);
    // A file being replaced exists for a moment under a temporary name: the
    // status file is rewritten all the time.
    let mut inside = Vec::new();
    for entry in fs::read_dir(&daemon.dir).unwrap().flatten() {
        let name = entry.file_name().into_string().unwrap();
        if !name.ends_with(".tmp") {
            inside.push(name);
        }
    }
    inside.sort();
    assert_eq!(inside, ["daemon.lock", "inbox.jsonl", "jobs", "outbox.jsonl", "pmq.log", "pmq.sh", "status.json"]);
    for entry in fs::read_dir(daemon.path("jobs")).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        assert!(name.starts_with("_h_"), "{name}");
    }
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_status_file_describes_the_daemon() {
    let mut daemon = start_with(|config| config.max_timeout = Some(Duration::from_secs(3600))).await;
    let read =
        |daemon: &Harness| serde_json::from_slice::<Value>(&fs::read(daemon.path("status.json")).unwrap()).unwrap();
    let status = read(&daemon);
    assert_eq!(status["state"], "running");
    assert_eq!(status["pid"], std::process::id());
    assert_eq!(status["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(status["os"], std::env::consts::OS);
    assert_eq!(status["shell"], "sh");
    assert_eq!(status["cwd"], daemon.root.path().to_str().unwrap());
    assert_eq!(status["default_timeout"], "5m0s");
    assert_eq!(status["max_timeout"], "1h0m0s");
    assert_eq!(status["max_output"], 65536);
    assert_eq!(status["max_output_limit"], 1 << 20);
    assert_eq!(status["bg_jobs"], 4);
    assert_eq!(status["epoch"], 0);
    assert_eq!(status["approve"], false);
    assert_eq!(status["running"], json!([]));
    assert_eq!(status["queued"], 0);
    assert_eq!(status["presets"], json!(["ci", "quiet-npm"]));
    // The helper script finds this line without a JSON parser.
    assert!(fs::read_to_string(daemon.path("status.json")).unwrap().contains("\"state\": \"running\""));

    // The heartbeat moves on by itself.
    let first = status["heartbeat"].as_str().unwrap().to_string();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_ne!(read(&daemon)["heartbeat"].as_str().unwrap(), first);

    daemon.send(json!({"id": "long", "cmd": "sleep 30"}));
    daemon.send(json!({"id": "behind", "cmd": "true"}));
    daemon.until("long", Status::Started).await;
    eventually("the status file lists the running command", || read(&daemon)["running"] == json!(["long"])).await;
    let status = read(&daemon);
    assert_eq!(status["queued"], 1);
    assert_eq!(status["jobs"][0]["id"], "long");
    assert_eq!(status["jobs"][0]["cmd"], "sleep 30");
    assert!(pmq_rs::util::parse_rfc3339(status["jobs"][0]["since"].as_str().unwrap()).is_some());

    let root = daemon.stop().await;
    let status: Value = serde_json::from_slice(&fs::read(root.path().join(".pmq/status.json")).unwrap()).unwrap();
    assert_eq!(status["state"], "stopped");
    assert_eq!(status["running"], json!([]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_can_set_its_options() {
    require(&["bash"]);
    let daemon = start().await;
    fs::create_dir(daemon.root.path().join("sub")).unwrap();
    daemon.send(
        json!({"id": "env", "cmd": "echo \"$GREETING $TARGET\"", "env": {"GREETING": "hello", "TARGET": "wörld"}}),
    );
    daemon.send(json!({"id": "stdin", "cmd": "cat; echo", "stdin": "from stdin"}));
    daemon.send(json!({"id": "nostdin", "cmd": "cat; echo eof"}));
    daemon.send(json!({"id": "bash", "cmd": "echo \"${BASH_VERSION:+is bash}\"", "shell": "bash"}));
    daemon
        .send(json!({"id": "abs", "cmd": "pwd -P", "cwd": fs::canonicalize(daemon.root.path().join("sub")).unwrap()}));
    assert_eq!(daemon.result("env").await.output, "hello wörld\n");
    assert_eq!(daemon.result("stdin").await.output, "from stdin\n");
    assert_eq!(daemon.result("nostdin").await.output, "eof\n");
    assert_eq!(daemon.result("bash").await.output, "is bash\n");
    assert!(daemon.result("abs").await.output.trim().ends_with("/sub"));
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bad_options_fail_without_running() {
    let daemon = start().await;
    let bad = [
        (json!({"shell": "fish"}), "bad \"shell\" \"fish\""),
        (json!({"shell": "cmd"}), "only available on Windows"),
        (json!({"timeout": "soon"}), "bad \"timeout\" \"soon\""),
        (json!({"timeout": "0s"}), "bad \"timeout\""),
        (json!({"cwd": "no/such/dir"}), "bad \"cwd\""),
        (json!({"max_output": -5}), "bad \"max_output\" -5"),
        (json!({"env": {"A=B": "x"}}), "bad \"env\" name"),
        (json!({"preset": "nope"}), "unknown \"preset\" \"nope\": there are ci, quiet-npm"),
        (json!({"args": ["x"]}), "\"args\" needs \"script\""),
    ];
    for (index, (options, _)) in bad.iter().enumerate() {
        let mut request = json!({"id": format!("bad{index}"), "cmd": "echo ran >> ran.txt"});
        request.as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
        daemon.send(request);
    }
    for (index, (_, reason)) in bad.iter().enumerate() {
        let id = format!("bad{index}");
        let result = daemon.result(&id).await;
        assert_eq!((result.status, result.exit), (Status::Failed, -1), "{id}");
        assert!(result.output.starts_with("pmq: ") && result.output.contains(reason), "{id}: {}", result.output);
        assert_eq!(daemon.statuses(&id), ["failed"], "{id} must not have started");
    }
    assert!(!daemon.root.path().join("ran.txt").exists());
    assert_eq!(daemon.logged("bad_request").len(), bad.len());
    // A shell that does not exist is found out only when it is started.
    daemon.send(json!({"id": "ok", "cmd": "echo fine"}));
    assert_eq!(daemon.result("ok").await.output, "fine\n");
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_shell_is_reported() {
    // A shell that is certainly not installed: an empty PATH for the
    // command, and a daemon told to use a shell this machine may not have.
    let daemon = start_with(|config| config.shell = pmq_rs::shell::Shell::Pwsh).await;
    daemon.send(json!({"id": "t1", "cmd": "echo hi", "shell": "bash", "env": {"PATH": "/nonexistent"}}));
    let result = daemon.result("t1").await;
    assert_eq!((result.status, result.exit), (Status::Failed, -1));
    assert_eq!(result.output, "pmq: cannot start \"bash\": it is not installed on the host, or not on its PATH\n");
    assert_eq!(daemon.statuses("t1"), ["started", "failed"]);

    // The daemon looks for its own shell when it starts and says so at once
    // if it is missing, instead of leaving it to the first command.
    let status = || fs::read_to_string(daemon.path("status.json")).unwrap();
    if find_program("pwsh").is_none() {
        eventually("the missing shell is noted", || status().contains("\"shell_version\": \"not installed\"")).await;
        let warned = daemon.logged("shell_not_found");
        assert_eq!(warned.len(), 1);
        assert_eq!((warned[0]["level"].as_str(), warned[0]["shell"].as_str()), (Some("WARN"), Some("pwsh")));
        daemon.send(json!({"id": "t2", "cmd": "echo hi"}));
        assert!(daemon.result("t2").await.output.contains("cannot start \"pwsh\": it is not installed"));
    }
    daemon.stop().await;

    // A shell that is there is not complained about, and says what it is.
    require(&["bash"]);
    let daemon = start_with(|config| config.shell = pmq_rs::shell::Shell::Bash).await;
    eventually("the shell was looked at", || {
        fs::read_to_string(daemon.path("status.json")).unwrap().contains("\"shell_version\": \"")
    })
    .await;
    assert!(!fs::read_to_string(daemon.path("status.json")).unwrap().contains("not installed"));
    assert_eq!(daemon.logged("shell_not_found").len(), 0);
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_commands_run_beside_the_queue() {
    let mut daemon = start().await;
    daemon.send(json!({"id": "front", "cmd": "sleep 1; echo front"}));
    daemon.send(json!({"id": "behind", "cmd": "echo behind"}));
    daemon.send(json!({"id": "side", "cmd": "echo side", "bg": true}));
    assert_eq!(daemon.result("side").await.output, "side\n");
    assert!(!daemon.path("jobs/front.json").exists(), "the background command should finish first");
    daemon.result("behind").await;
    let finals: Vec<String> = daemon
        .outbox()
        .iter()
        .filter(|line| line["status"] != "started")
        .map(|line| line["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(finals, ["side", "front", "behind"]);
    assert!(daemon.until("side", Status::Done).await.bg);
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_commands_are_capped() {
    let daemon = start_with(|config| config.jobs = 2).await;
    for n in 0..6 {
        daemon.send(json!({"id": format!("bg{n}"), "cmd": "echo start >> trace.txt; sleep 0.3; echo end >> trace.txt", "bg": true}));
    }
    for n in 0..6 {
        daemon.result(&format!("bg{n}")).await;
    }
    let (mut running, mut most) = (0, 0);
    for line in fs::read_to_string(daemon.root.path().join("trace.txt")).unwrap().lines() {
        running += if line == "start" { 1 } else { -1 };
        most = most.max(running);
    }
    assert_eq!(most, 2);
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_interrupts_everything_that_runs() {
    let mut daemon = start().await;
    daemon.send(json!({"id": "front", "cmd": "sleep 30"}));
    daemon.send(json!({"id": "side1", "cmd": "sleep 30", "bg": true}));
    daemon.send(json!({"id": "side2", "cmd": "sleep 30", "bg": true}));
    daemon.send(json!({"id": "queued", "cmd": "sleep 30"}));
    for id in ["front", "side1", "side2"] {
        daemon.until(id, Status::Started).await;
    }
    let root = daemon.stop().await;
    let outbox = fs::read_to_string(root.path().join(".pmq/outbox.jsonl")).unwrap();
    let lines: Vec<Value> = outbox.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    for id in ["front", "side1", "side2"] {
        let statuses: Vec<&str> =
            lines.iter().filter(|line| line["id"] == id).map(|line| line["status"].as_str().unwrap()).collect();
        assert_eq!(statuses, ["started", "interrupted"], "{id}");
    }
    assert!(!lines.iter().any(|line| line["id"] == "queued"), "a queued request is left for the next daemon");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_holds_every_command_until_the_operator_decides() {
    let mut daemon = start_with(|config| {
        config.approve = true;
        config.allow = vec!["echo allowed".to_string(), " git status ".to_string()];
    })
    .await;
    daemon.send(json!({"id": "yes", "cmd": "echo yes >> ran.txt"}));
    daemon.send(json!({"id": "no", "cmd": "echo no >> ran.txt"}));
    daemon.until("yes", Status::Pending).await;
    daemon.until("no", Status::Pending).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(daemon.statuses("yes"), ["pending"]);
    assert!(!daemon.root.path().join("ran.txt").exists());
    let status: Value = serde_json::from_slice(&fs::read(daemon.path("status.json")).unwrap()).unwrap();
    assert_eq!(status["pending"], json!(["yes", "no"]));
    assert_eq!(status["approve"], true);

    daemon.action(Action::Reject("no".into())).await;
    let rejected = daemon.result("no").await;
    assert_eq!((rejected.status, rejected.exit), (Status::Rejected, -1));
    assert!(rejected.output.contains("rejected by the operator"));
    assert_eq!(daemon.statuses("no"), ["pending", "rejected"]);

    daemon.action(Action::Approve("yes".into())).await;
    assert_eq!(daemon.result("yes").await.status, Status::Done);
    assert_eq!(daemon.statuses("yes"), ["pending", "started", "done"]);
    assert_eq!(fs::read_to_string(daemon.root.path().join("ran.txt")).unwrap(), "yes\n");

    // An allowed prefix runs at once, unless something could chain another
    // command or change what the command means.
    daemon.send(json!({"id": "ok1", "cmd": "echo allowed"}));
    daemon.send(json!({"id": "ok2", "cmd": "  echo allowed and more  "}));
    assert_eq!(daemon.result("ok1").await.output, "allowed\n");
    assert_eq!(daemon.result("ok2").await.output, "allowed and more\n");
    assert_eq!(daemon.statuses("ok1"), ["started", "done"]);
    let held = [
        json!({"cmd": "echo allowedx"}),
        json!({"cmd": "echo allowed; rm -rf x"}),
        json!({"cmd": "echo allowed $(id)"}),
        json!({"cmd": "echo allowed > file"}),
        json!({"cmd": "echo allowed\nid"}),
        json!({"cmd": "echo allowed", "env": {"PATH": "/tmp/evil"}}),
        json!({"cmd": "echo allowed", "preset": "ci"}),
        json!({"cmd": "echo allowed", "shell": "bash"}),
        json!({"script": "echo allowed\n"}),
    ];
    for (index, request) in held.iter().enumerate() {
        let mut request = request.clone();
        request["id"] = json!(format!("held{index}"));
        daemon.send(request);
    }
    for index in 0..held.len() {
        daemon.until(&format!("held{index}"), Status::Pending).await;
    }
    assert_eq!(daemon.logged("approval_pending").len(), 2 + held.len());

    // A restart keeps what is pending pending, and notes it only once.
    let root = daemon.stop().await;
    let mut daemon = start_in(root, |config| config.approve = true).await;
    daemon.until("held0", Status::Pending).await;
    assert_eq!(daemon.statuses("held0"), ["pending"]);
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_mode_and_pause_can_be_switched_while_running() {
    let mut daemon = start().await;
    daemon.action(Action::ApproveMode(true)).await;
    eventually("approval is on", || {
        fs::read_to_string(daemon.path("status.json")).unwrap().contains("\"approve\": true")
    })
    .await;
    daemon.send(json!({"id": "a", "cmd": "echo a"}));
    daemon.send(json!({"id": "b", "cmd": "echo b"}));
    daemon.until("b", Status::Pending).await;
    // Switching it off lets everything that waited through.
    daemon.action(Action::ApproveMode(false)).await;
    assert_eq!(daemon.result("a").await.output, "a\n");
    assert_eq!(daemon.result("b").await.output, "b\n");
    assert_eq!(daemon.statuses("b"), ["pending", "started", "done"]);

    daemon.action(Action::Pause(true)).await;
    eventually("the queue is paused", || {
        fs::read_to_string(daemon.path("status.json")).unwrap().contains("\"paused\": true")
    })
    .await;
    daemon.send(json!({"id": "c", "cmd": "echo c"}));
    daemon.send(json!({"id": "d", "cmd": "echo d", "bg": true}));
    daemon.until("d", Status::Queued).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(daemon.statuses("c"), [] as [&str; 0]);
    assert_eq!(daemon.statuses("d"), [] as [&str; 0]);
    daemon.action(Action::Pause(false)).await;
    assert_eq!(daemon.result("c").await.output, "c\n");
    assert_eq!(daemon.result("d").await.output, "d\n");
    assert_eq!(daemon.logged("pause").len(), 2);
    assert_eq!(daemon.logged("approve_mode").len(), 2);
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_terminal_prompt_approves_and_rejects() {
    let (events, seen) = tokio::sync::mpsc::unbounded_channel();
    let daemon = start_with(|config| {
        config.approve = true;
        config.events = Some(events);
    })
    .await;
    // Yes to the first, no to the second, then the input ends.
    pmq_rs::serve::approve_on_terminal(Cursor::new("YES\nwhatever\n"), std::io::sink(), seen, daemon.act.clone());
    daemon.send(json!({"id": "first", "cmd": "echo first"}));
    daemon.send(json!({"id": "second", "cmd": "echo second"}));
    daemon.send(json!({"id": "third", "cmd": "echo third"}));
    assert_eq!(daemon.result("first").await.status, Status::Done);
    assert_eq!(daemon.result("second").await.status, Status::Rejected);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(daemon.statuses("third"), ["pending"], "with nobody left to ask, it stays pending");
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clean_archives_everything_and_starts_a_new_epoch() {
    let mut daemon = start().await;
    daemon.send(json!({"id": "a", "cmd": "echo a >> ran.txt"}));
    daemon.result("a").await;
    daemon.send(json!({"id": "long", "cmd": "sleep 30"}));
    daemon.send(json!({"id": "queued", "cmd": "echo never"}));
    daemon.until("long", Status::Started).await;

    // Busy: refused without force.
    daemon.send(json!({"id": "z1", "clean": true}));
    let refused = daemon.result("z1").await;
    assert_eq!((refused.status, refused.exit), (Status::Failed, 1));
    assert!(refused.output.contains("not cleaned: 1 running, 1 waiting"), "{}", refused.output);
    assert_eq!(daemon.logged("clean_refused").len(), 1);

    daemon.send(json!({"id": "z2", "clean": true, "force": true}));
    let cleaned = daemon.result("z2").await;
    assert_eq!(cleaned.status, Status::Done);
    assert!(cleaned.output.starts_with("pmq: cleaned; epoch 1; old files are in archive/"), "{}", cleaned.output);
    let archive = daemon.path(cleaned.output.trim().rsplit(' ').next().unwrap());
    assert!(archive.file_name().unwrap().to_str().unwrap().ends_with("-epoch0"));

    // The archive holds the whole story of the old epoch.
    let old_outbox = fs::read_to_string(archive.join("outbox.jsonl")).unwrap();
    let last_of = |id: &str| {
        old_outbox
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .rfind(|line| line["id"] == id)
            .unwrap()
    };
    assert_eq!(last_of("long")["status"], "cancelled");
    assert_eq!(last_of("queued")["status"], "cancelled");
    assert!(fs::read_to_string(archive.join("inbox.jsonl")).unwrap().contains("\"z2\""));
    assert!(archive.join("jobs/a.log").is_file());

    // What is left is empty but for the clean's own result.
    assert_eq!(fs::read_to_string(daemon.path("inbox.jsonl")).unwrap(), "");
    assert_eq!(daemon.statuses("z2"), ["done"]);
    assert_eq!(daemon.outbox().len(), 1);
    assert!(!daemon.path("jobs/a.log").exists());
    let status: Value = serde_json::from_slice(&fs::read(daemon.path("status.json")).unwrap()).unwrap();
    assert_eq!(status["epoch"], 1);

    // Ids start over.
    daemon.send(json!({"id": "a", "cmd": "echo again >> ran.txt"}));
    daemon.result("a").await;
    assert_eq!(fs::read_to_string(daemon.root.path().join("ran.txt")).unwrap(), "a\nagain\n");

    // Purge deletes instead; the operator can ask for it too.
    daemon.action(Action::Clean { force: false, purge: true }).await;
    eventually("the second clean is done", || {
        fs::read_to_string(daemon.path("status.json")).unwrap().contains("\"epoch\": 2")
    })
    .await;
    assert_eq!(fs::read_dir(daemon.path("archive")).unwrap().count(), 1);
    assert!(daemon.outbox_text().contains("cleaned; epoch 2\\n"));

    // The epoch survives a restart.
    let root = daemon.stop().await;
    let daemon = start_in(root, |_| {}).await;
    let status: Value = serde_json::from_slice(&fs::read(daemon.path("status.json")).unwrap()).unwrap();
    assert_eq!(status["epoch"], 2);
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_log_file_rotates() {
    let dir = tempfile::tempdir().unwrap();
    let logger = Logger::open_with_limit(dir.path(), None, None, 2000).unwrap();
    for n in 0..100 {
        logger.info("event", &[("n", n.into()), ("padding", "x".repeat(40).into())]);
    }
    let current = fs::read_to_string(dir.path().join("pmq.log")).unwrap();
    let older = fs::read_to_string(dir.path().join("pmq.log.1")).unwrap();
    assert!(current.len() <= 2000 && older.len() <= 2000, "{} {}", current.len(), older.len());
    assert!(current.trim_end().ends_with("}"));
    // Nothing is lost at the seam.
    let first_current: Value = serde_json::from_str(current.lines().next().unwrap()).unwrap();
    let last_older: Value = serde_json::from_str(older.lines().last().unwrap()).unwrap();
    assert_eq!(first_current["n"].as_u64().unwrap(), last_older["n"].as_u64().unwrap() + 1);
    assert_eq!(serde_json::from_str::<Value>(current.lines().last().unwrap()).unwrap()["n"], 99);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_time_limit_kills_the_whole_process_group() {
    let daemon = start().await;
    daemon.send(json!({"id": "tree", "cmd": "sh -c 'sleep 60 & echo $! > grandchild.pid; wait' & echo $! > child.pid; wait", "timeout": "500ms"}));
    assert_eq!(daemon.result("tree").await.status, Status::Timeout);
    for file in ["child.pid", "grandchild.pid"] {
        let pid = fs::read_to_string(daemon.root.path().join(file)).unwrap();
        eventually("the process is gone", || !process_exists(&pid)).await;
    }
    daemon.stop().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_background_child_holding_the_output_does_not_hang_the_result() {
    let daemon = start().await;
    let began = Instant::now();
    daemon.send(json!({"id": "leaky", "cmd": "sleep 20 & echo $! > child.pid; echo done talking"}));
    let result = daemon.result("leaky").await;
    assert!(began.elapsed() < Duration::from_secs(8), "{:?}", began.elapsed());
    assert_eq!((result.status, result.exit), (Status::Done, 0));
    assert!(result.output.starts_with("done talking\n"), "{}", result.output);
    assert!(result.output.contains("still holds its output"), "{}", result.output);
    // The command ended normally, so what it left behind keeps running.
    let pid = fs::read_to_string(daemon.root.path().join("child.pid")).unwrap();
    assert!(process_exists(&pid));
    end_process(&pid);
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_script_needs_no_quoting() {
    require(&["bash"]);
    let daemon = start().await;
    let script = "#!/usr/bin/env bash\nset -euo pipefail\nwords=(one \"two words\" 'it''s')\nprintf '%s|' \"${words[@]}\" \"$@\"\necho\ncat <<'END'\n$HOME \"quoted\" `ticks` \\back\nEND\n";
    daemon.send(json!({"id": "s1", "script": script, "args": ["arg one", "$x"]}));
    let result = daemon.result("s1").await;
    assert_eq!(result.status, Status::Done, "{}", result.output);
    assert_eq!(result.output, "one|two words|its|arg one|$x|\n$HOME \"quoted\" `ticks` \\back\n");
    assert_eq!(fs::read_to_string(daemon.path("jobs/s1.script.sh")).unwrap(), script);
    // The shebang picked bash although the daemon's shell is sh.
    assert_eq!(daemon.logged("command_start")[0]["shell"], "bash");
    assert_eq!(daemon.logged("command_start")[0]["cmd"], "[script] set -euo pipefail …");

    // Without a shebang it is the daemon's shell; "shell" overrides both.
    daemon.send(json!({"id": "s2", "script": "echo \"${BASH_VERSION:-plain sh}\"\nexit 7\n"}));
    let result = daemon.result("s2").await;
    assert_eq!((result.status, result.exit), (Status::Failed, 7));
    daemon.send(
        json!({"id": "s3", "script": "#!/bin/sh\necho \"${BASH_VERSION:+bash}\"\n", "shell": "bash", "cwd": ".pmq"}),
    );
    assert_eq!(daemon.result("s3").await.output, "bash\n");

    daemon.send(json!({"id": "s4", "script": "x".repeat((1 << 20) + 1)}));
    assert!(daemon.result("s4").await.output.contains("the most is 1048576"));
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn split_returns_stdout_and_stderr_apart() {
    let daemon = start().await;
    daemon.send(json!({"id": "sp", "cmd": "echo to-out; echo to-err >&2; echo more-out; exit 4", "split": true}));
    let result = daemon.result("sp").await;
    assert_eq!((result.status, result.exit), (Status::Failed, 4));
    assert_eq!(result.stdout.as_deref(), Some("to-out\nmore-out\n"));
    assert_eq!(result.stderr.as_deref(), Some("to-err\n"));
    assert_eq!(result.output_bytes, 23);
    let mut combined: Vec<&str> = result.output.lines().collect();
    combined.sort_unstable();
    assert_eq!(combined, ["more-out", "to-err", "to-out"]);
    assert_eq!(fs::read_to_string(daemon.path("jobs/sp.out")).unwrap(), "to-out\nmore-out\n");
    assert_eq!(fs::read_to_string(daemon.path("jobs/sp.err")).unwrap(), "to-err\n");

    // Without it there is one stream, in the order it was written.
    daemon.send(json!({"id": "one", "cmd": "echo 1; echo 2 >&2; echo 3; echo 4 >&2"}));
    let result = daemon.result("one").await;
    assert_eq!(result.output, "1\n2\n3\n4\n");
    assert_eq!((result.stdout, result.stderr), (None, None));
    assert!(!daemon.outbox_text().lines().last().unwrap().contains("\"stdout\""));
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn presets_set_the_environment() {
    let daemon = start().await;
    fs::write(daemon.path("presets.json"), r#"{"compose": {"COMPOSE_FILE": "ci.yaml", "CI": "from-preset"}}"#).unwrap();
    daemon.send(json!({"id": "p1", "cmd": "echo \"$COMPOSE_FILE $CI $npm_config_loglevel\"", "preset": ["compose", "quiet-npm"]}));
    assert_eq!(daemon.result("p1").await.output, "ci.yaml from-preset error\n");
    // Later presets win over earlier ones, and "env" over both.
    daemon.send(json!({"id": "p2", "cmd": "echo \"$CI\"", "preset": ["compose", "ci"]}));
    daemon.send(json!({"id": "p3", "cmd": "echo \"$CI\"", "preset": "ci", "env": {"CI": "mine"}}));
    assert_eq!(daemon.result("p2").await.output, "true\n");
    assert_eq!(daemon.result("p3").await.output, "mine\n");
    eventually("the status file lists the new preset", || {
        fs::read_to_string(daemon.path("status.json")).unwrap().contains("\"compose\"")
    })
    .await;
    // A broken file is said so, and the built-in ones still work.
    fs::write(daemon.path("presets.json"), "{oops").unwrap();
    daemon.send(json!({"id": "p4", "cmd": "true", "preset": "compose"}));
    assert!(daemon.result("p4").await.output.contains("presets.json is not usable"));
    daemon.send(json!({"id": "p5", "cmd": "echo \"$CI\"", "preset": "ci"}));
    assert_eq!(daemon.result("p5").await.output, "true\n");
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_short_command_is_answered_quickly() {
    let daemon = start_with(|config| {
        config.poll = Duration::from_millis(100);
        config.poll_active = Duration::from_millis(10);
    })
    .await;
    let client = daemon.client();
    // The first request after a quiet spell pays for the idle interval; the
    // ones that follow it are noticed within the active one.
    let mut slowest = Duration::ZERO;
    for n in 0..20 {
        let request = pmq_rs::protocol::Request { id: format!("q{n}"), cmd: "true".into(), ..Default::default() };
        let began = Instant::now();
        client.submit(&request).unwrap();
        client.wait(&request.id, Some(PATIENCE)).await.unwrap();
        if n > 0 {
            slowest = slowest.max(began.elapsed());
        }
    }
    assert!(slowest < Duration::from_millis(90), "slowest round trip was {slowest:?}");
    daemon.stop().await;
}
