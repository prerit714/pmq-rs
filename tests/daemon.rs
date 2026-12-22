#![cfg(unix)]
//! The guarantees of the protocol, checked against a real daemon that runs
//! real commands in a temporary folder.

mod common;

use std::fs;
use std::time::{Duration, Instant};

use common::*;
use pmq_rs::protocol::{Action, Status};
use serde_json::{Value, json};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_produces_exactly_one_result() {
    let daemon = start().await;
    daemon.send(json!({"id": "t1", "cmd": "echo hello"}));
    let result = daemon.result("t1").await;
    assert_eq!(result.status, Status::Done);
    assert_eq!(result.exit, 0);
    assert_eq!(result.output, "hello\n");
    assert_eq!(result.output_bytes, 6);
    assert_eq!(result.output_file, "jobs/t1.log");
    assert!(!result.truncated);
    assert!(pmq_rs::util::parse_rfc3339(&result.time).is_some(), "{}", result.time);

    assert_eq!(daemon.statuses("t1"), ["started", "done"]);
    assert_eq!(fs::read_to_string(daemon.path("jobs/t1.log")).unwrap(), "hello\n");
    // The result file is the final outbox line.
    let last = daemon.outbox_text().lines().last().unwrap().to_string();
    assert_eq!(fs::read_to_string(daemon.path("jobs/t1.json")).unwrap().trim_end(), last);
    let started = &daemon.outbox()[0];
    assert_eq!(started["output_file"], "jobs/t1.log");

    // Nothing more is written for it, however long the daemon runs.
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(daemon.statuses("t1"), ["started", "done"]);
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_non_zero_exit_is_failed() {
    let daemon = start().await;
    daemon.send(json!({"id": "t1", "cmd": "echo before; exit 3"}));
    let result = daemon.result("t1").await;
    assert_eq!((result.status, result.exit), (Status::Failed, 3));
    assert_eq!(result.output, "before\n");
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_queue_keeps_its_order() {
    let daemon = start().await;
    let mut lines = String::new();
    for n in 0..8 {
        // Later commands are quicker, so any overlap would show.
        lines.push_str(&format!(
            "{}\n",
            json!({"id": format!("o{n}"), "cmd": format!("sleep 0.0{}; echo {n} >> order.txt", 8 - n)})
        ));
    }
    daemon.send_raw(&lines);
    daemon.result("o7").await;
    assert_eq!(fs::read_to_string(daemon.root.path().join("order.txt")).unwrap(), "0\n1\n2\n3\n4\n5\n6\n7\n");
    let order: Vec<String> = daemon
        .outbox()
        .iter()
        .map(|line| format!("{} {}", line["id"].as_str().unwrap(), line["status"].as_str().unwrap()))
        .collect();
    let expected: Vec<String> = (0..8).flat_map(|n| [format!("o{n} started"), format!("o{n} done")]).collect();
    assert_eq!(order, expected);
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn awkward_output_round_trips() {
    let daemon = start().await;
    let text = "quote \" backslash \\ tab \t <tag> & 'single' ünïcödé 日本語 🎉 \u{2028} end";
    fs::write(daemon.root.path().join("awkward.txt"), text).unwrap();
    daemon.send(
        json!({"id": "t1", "cmd": "cat awkward.txt; printf '\\nbad:\\377\\376\\n'; printf 'cr\\r\\nnul:\\000:\\n'"}),
    );
    let result = daemon.result("t1").await;
    assert_eq!(result.status, Status::Done);
    assert_eq!(result.output, format!("{text}\nbad:\u{FFFD}\u{FFFD}\ncr\r\nnul:\0:\n"));
    // The outbox keeps < > & readable instead of escaping them.
    assert!(daemon.outbox_text().contains("<tag> & 'single'"));
    for line in daemon.outbox_text().lines() {
        serde_json::from_str::<Value>(line).unwrap();
    }
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_line_without_its_newline_waits() {
    let daemon = start().await;
    daemon.send_raw(r#"{"id":"t1","cmd":"echo partial"}"#);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(daemon.outbox_text(), "", "a line still being written was run");
    daemon.send_raw("\n");
    assert_eq!(daemon.result("t1").await.output, "partial\n");
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bad_lines_are_skipped_and_logged_once() {
    let daemon = start().await;
    daemon.send_raw("this is not json\n");
    daemon.send_raw("{\"cmd\":\"echo no id\"}\n");
    daemon.send_raw("{\"id\":\"both\",\"cmd\":\"echo x\",\"cancel\":\"y\"}\n");
    daemon.send_raw("{\"id\":\"none\"}\n");
    daemon.send_raw("{\"id\":\"typed\",\"cmd\":\"echo x\",\"bg\":\"yes\"}\n");
    daemon.send_raw("\n   \n");
    daemon.send(json!({"id": "good", "cmd": "echo fine"}));
    assert_eq!(daemon.result("good").await.output, "fine\n");
    // Rewriting the file makes the daemon read every line again.
    let inbox = fs::read_to_string(daemon.path("inbox.jsonl")).unwrap();
    fs::write(daemon.path("inbox.jsonl"), format!("{inbox}{}\n", json!({"id": "later", "cmd": "echo also"}))).unwrap();
    assert_eq!(daemon.result("later").await.output, "also\n");

    let bad = daemon.logged("inbox_bad_line");
    assert_eq!(bad.len(), 5, "{bad:?}");
    assert_eq!(bad.iter().map(|event| event["line"].as_u64().unwrap()).collect::<Vec<_>>(), [1, 2, 3, 4, 5]);
    assert!(bad[1]["reason"].as_str().unwrap().contains("\"id\" is required"));
    assert!(bad[2]["reason"].as_str().unwrap().contains("exactly one of"));
    let ids: Vec<&str> = daemon
        .outbox()
        .iter()
        .map(|line| line["id"].as_str().unwrap().to_string())
        .map(|id| if id == "good" { "good" } else { "later" })
        .collect();
    assert_eq!(ids, ["good", "good", "later", "later"]);
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_duplicate_id_runs_once() {
    let daemon = start().await;
    daemon.send(json!({"id": "dup", "cmd": "echo first >> ran.txt"}));
    daemon.send(json!({"id": "dup", "cmd": "echo second >> ran.txt"}));
    daemon.result("dup").await;
    daemon.send(json!({"id": "dup", "cmd": "echo third >> ran.txt"}));
    daemon.send(json!({"id": "after", "cmd": "true"}));
    daemon.result("after").await;
    assert_eq!(fs::read_to_string(daemon.root.path().join("ran.txt")).unwrap(), "first\n");
    assert_eq!(daemon.statuses("dup"), ["started", "done"]);
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rewriting_the_inbox_does_not_run_anything_again() {
    let daemon = start().await;
    let first = json!({"id": "a", "cmd": "echo a >> ran.txt"});
    let second = json!({"id": "b", "cmd": "echo b >> ran.txt"});
    daemon.send(first.clone());
    daemon.send(second.clone());
    daemon.result("b").await;
    // An editor that rewrites the file: reordered, reformatted, one added.
    let third = json!({"id": "c", "cmd": "echo c >> ran.txt"});
    fs::write(daemon.path("inbox.jsonl"), format!("{third}\n  {second}  \n{first}\n")).unwrap();
    daemon.result("c").await;
    // And one that shortens it.
    fs::write(daemon.path("inbox.jsonl"), format!("{}\n", json!({"id": "d", "cmd": "echo d >> ran.txt"}))).unwrap();
    daemon.result("d").await;
    assert_eq!(fs::read_to_string(daemon.root.path().join("ran.txt")).unwrap(), "a\nb\nc\nd\n");
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_inbox_may_be_deleted_and_made_again() {
    let daemon = start().await;
    daemon.send(json!({"id": "a", "cmd": "echo a >> ran.txt"}));
    daemon.result("a").await;
    fs::remove_file(daemon.path("inbox.jsonl")).unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    daemon.send(json!({"id": "a", "cmd": "echo again >> ran.txt"}));
    daemon.send(json!({"id": "b", "cmd": "echo b >> ran.txt"}));
    daemon.result("b").await;
    assert_eq!(fs::read_to_string(daemon.root.path().join("ran.txt")).unwrap(), "a\nb\n");
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn many_appends_each_run_once() {
    let daemon = start().await;
    for n in 0..60 {
        daemon.send(json!({"id": format!("n{n}"), "cmd": format!("echo {n} >> ran.txt"), "bg": n % 3 == 0}));
        if n % 7 == 0 {
            tokio::time::sleep(Duration::from_millis(3)).await;
        }
    }
    for n in 0..60 {
        assert_eq!(daemon.result(&format!("n{n}")).await.status, Status::Done);
    }
    let mut ran: Vec<u32> = fs::read_to_string(daemon.root.path().join("ran.txt"))
        .unwrap()
        .lines()
        .map(|line| line.parse().unwrap())
        .collect();
    ran.sort_unstable();
    assert_eq!(ran, (0..60).collect::<Vec<_>>());
    assert_eq!(daemon.outbox().len(), 120);
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_time_limit_ends_the_command() {
    let daemon = start().await;
    let began = Instant::now();
    daemon.send(json!({"id": "slow", "cmd": "echo started; sleep 30; echo never", "timeout": "300ms"}));
    let result = daemon.result("slow").await;
    assert_eq!((result.status, result.exit), (Status::Timeout, -1));
    assert_eq!(result.output, "started\n");
    assert!(began.elapsed() < Duration::from_secs(10));
    assert!(result.duration_ms >= 300 && result.duration_ms < 5000, "{}", result.duration_ms);
    // The queue goes on.
    daemon.send(json!({"id": "next", "cmd": "echo next"}));
    assert_eq!(daemon.result("next").await.output, "next\n");
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_daemon_limits_what_a_request_may_ask_for() {
    let daemon = start_with(|config| config.max_timeout = Some(Duration::from_millis(300))).await;
    daemon.send(json!({"id": "slow", "cmd": "sleep 30", "timeout": "1h"}));
    assert_eq!(daemon.result("slow").await.status, Status::Timeout);
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_does_not_run_anything_again() {
    let daemon = start().await;
    daemon.send(json!({"id": "a", "cmd": "echo a >> ran.txt"}));
    daemon.result("a").await;
    let root = daemon.stop().await;
    let status: Value = serde_json::from_slice(&fs::read(root.path().join(".pmq/status.json")).unwrap()).unwrap();
    assert_eq!(status["state"], "stopped");

    // A request that arrives while no daemon runs is picked up by the next.
    let inbox = root.path().join(".pmq/inbox.jsonl");
    let mut text = fs::read_to_string(&inbox).unwrap();
    text.push_str(&format!("{}\n", json!({"id": "b", "cmd": "echo b >> ran.txt"})));
    fs::write(&inbox, text).unwrap();

    let mut daemon = start_in(root, |_| {}).await;
    daemon.result("b").await;
    assert_eq!(fs::read_to_string(daemon.root.path().join("ran.txt")).unwrap(), "a\nb\n");
    assert_eq!(daemon.statuses("a"), ["started", "done"]);
    // The observer learns about the old request, and then its command.
    let old = daemon.until("a", Status::Done).await;
    assert!(old.cmd.is_empty() || old.cmd == "echo a >> ran.txt");
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_mid_command_is_recorded_as_interrupted() {
    let mut daemon = start().await;
    daemon.send(json!({"id": "long", "cmd": "echo begun; sleep 30"}));
    daemon.send(json!({"id": "queued", "cmd": "echo later >> ran.txt"}));
    daemon.until("long", Status::Started).await;
    let began = Instant::now();
    let root = daemon.stop().await;
    assert!(began.elapsed() < Duration::from_secs(10));
    let outbox = fs::read_to_string(root.path().join(".pmq/outbox.jsonl")).unwrap();
    let lines: Vec<Value> = outbox.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(lines.len(), 2, "{outbox}");
    assert_eq!(lines[1]["status"], "interrupted");
    assert_eq!(lines[1]["exit"], -1);

    // The next daemon leaves it alone and runs what was still queued.
    let daemon = start_in(root, |_| {}).await;
    daemon.result("queued").await;
    assert_eq!(daemon.statuses("long"), ["started", "interrupted"]);
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_the_last_daemon_never_finished_is_closed_not_run_again() {
    // What a daemon that was killed leaves behind: `started`, no final line,
    // and half of the line it was writing.
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join(".pmq");
    fs::create_dir_all(dir.join("jobs")).unwrap();
    fs::write(
        dir.join("inbox.jsonl"),
        format!(
            "{}\n{}\n",
            json!({"id": "crashed", "cmd": "echo crashed >> ran.txt"}),
            json!({"id": "fresh", "cmd": "echo fresh >> ran.txt"})
        ),
    )
    .unwrap();
    fs::write(
        dir.join("outbox.jsonl"),
        "{\"id\":\"crashed\",\"status\":\"started\",\"output_file\":\"jobs/crashed.log\",\"time\":\"2026-12-16T15:30:13Z\"}\n{\"id\":\"cra",
    )
    .unwrap();

    let daemon = start_in(root, |_| {}).await;
    daemon.result("fresh").await;
    let result = daemon.result("crashed").await;
    assert_eq!((result.status, result.exit), (Status::Interrupted, -1));
    assert!(result.output.contains("was not re-run"), "{}", result.output);
    assert_eq!(result.output_file, "jobs/crashed.log");
    assert_eq!(fs::read_to_string(daemon.root.path().join("ran.txt")).unwrap(), "fresh\n");
    assert_eq!(daemon.logged("recovered_interrupted").len(), 1);
    // The torn line was closed off, so every later line is whole.
    let text = daemon.outbox_text();
    assert!(text.lines().nth(1).unwrap().starts_with("{\"id\":\"cra"));
    for line in text.lines().skip(2) {
        serde_json::from_str::<Value>(line).unwrap();
    }
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn commands_run_in_the_daemons_directory() {
    let daemon = start().await;
    fs::create_dir(daemon.root.path().join("sub")).unwrap();
    daemon.send(json!({"id": "here", "cmd": "pwd -P"}));
    daemon.send(json!({"id": "there", "cmd": "pwd -P", "cwd": "sub"}));
    let root = fs::canonicalize(daemon.root.path()).unwrap();
    assert_eq!(daemon.result("here").await.output.trim(), root.to_str().unwrap());
    assert_eq!(daemon.result("there").await.output.trim(), root.join("sub").to_str().unwrap());
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_log_file_is_json_lines() {
    let daemon = start().await;
    daemon.send(json!({"id": "t1", "cmd": "exit 2"}));
    daemon.result("t1").await;
    let root = daemon.stop().await;
    let log = fs::read_to_string(root.path().join(".pmq/pmq.log")).unwrap();
    let events: Vec<Value> = log.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    let messages: Vec<&str> = events.iter().map(|event| event["msg"].as_str().unwrap()).collect();
    assert_eq!(messages, ["daemon_start", "command_start", "command_done", "daemon_stop"]);
    for event in &events {
        assert!(event["time"].is_string() && event["level"] == "INFO", "{event}");
    }
    assert_eq!(events[1]["cmd"], "exit 2");
    assert_eq!(events[2]["status"], "failed");
    assert_eq!(events[2]["exit"], 2);
    assert_eq!(events[3]["reason"], "signal");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_observer_sees_every_step() {
    let mut daemon = start().await;
    daemon.send(json!({"id": "t1", "cmd": "echo hi"}));
    let queued = daemon.until("t1", Status::Queued).await;
    assert_eq!((queued.cmd.as_str(), queued.name.as_str()), ("echo hi", "t1"));
    let started = daemon.until("t1", Status::Started).await;
    assert!(started.start.is_some() && started.end.is_none());
    let done = daemon.until("t1", Status::Done).await;
    assert!(done.end.is_some());
    assert_eq!(done.exit, 0);
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_daemon_is_refused() {
    let daemon = start().await;
    let mut second = config(daemon.root.path());
    second.log = pmq_rs::logging::Logger::discard();
    let (_stop, stopped) = pmq_rs::util::shutdown_channel();
    let error = pmq_rs::daemon::run(second, None, stopped).await.unwrap_err().to_string();
    assert!(error.contains("already serving"), "{error}");
    assert!(error.contains(&format!("pid {}", std::process::id())), "{error}");
    // The first one is untouched.
    daemon.send(json!({"id": "t1", "cmd": "echo still"}));
    assert_eq!(daemon.result("t1").await.output, "still\n");
    let root = daemon.stop().await;
    // And once it has stopped, the folder is free again.
    start_in(root, |_| {}).await.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_stops_a_running_command_and_its_children() {
    let mut daemon = start().await;
    daemon.send(json!({"id": "long", "cmd": "sleep 60 & echo $! > child.pid; echo begun; wait"}));
    daemon.until("long", Status::Started).await;
    let pid_file = daemon.root.path().join("child.pid");
    eventually("the child wrote its pid", || fs::read_to_string(&pid_file).is_ok_and(|pid| !pid.trim().is_empty()))
        .await;
    let pid = fs::read_to_string(&pid_file).unwrap();
    assert!(process_exists(&pid));

    daemon.send(json!({"id": "c1", "cancel": "long"}));
    let cancel = daemon.result("c1").await;
    assert_eq!((cancel.status, cancel.exit), (Status::Done, 0));
    assert!(cancel.output.contains("cancelling \"long\", which was running"), "{}", cancel.output);
    let result = daemon.result("long").await;
    assert_eq!((result.status, result.exit), (Status::Cancelled, -1));
    assert_eq!(result.output, "begun\n");
    eventually("the child is gone", || !process_exists(&pid)).await;
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_what_is_queued_unknown_or_finished() {
    let mut daemon = start().await;
    daemon.send(json!({"id": "long", "cmd": "sleep 30"}));
    daemon.send(json!({"id": "waiting", "cmd": "echo never >> ran.txt"}));
    daemon.until("long", Status::Started).await;

    daemon.send(json!({"id": "c1", "cancel": "waiting"}));
    assert!(daemon.result("c1").await.output.contains("cancelled \"waiting\" before it started"));
    let waiting = daemon.result("waiting").await;
    assert_eq!((waiting.status, waiting.exit), (Status::Cancelled, -1));
    assert_eq!(daemon.statuses("waiting"), ["cancelled"]);

    daemon.send(json!({"id": "c2", "cancel": "nobody"}));
    let unknown = daemon.result("c2").await;
    assert_eq!((unknown.status, unknown.exit), (Status::Failed, 1));
    assert!(unknown.output.contains("no request with id \"nobody\""));

    daemon.send(json!({"id": "c3", "cancel": "waiting"}));
    assert!(daemon.result("c3").await.output.contains("has already ended"));

    daemon.action(Action::Cancel("long".into())).await;
    assert_eq!(daemon.result("long").await.status, Status::Cancelled);
    assert!(!daemon.root.path().join("ran.txt").exists());
    let cancels = daemon.logged("cancel");
    assert_eq!(cancels.last().unwrap()["id"], "");
    assert_eq!(cancels.last().unwrap()["target"], "long");
    daemon.stop().await;
}
