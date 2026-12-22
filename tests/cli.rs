#![cfg(unix)]
//! The three ways to call the daemon: the pmq-rs commands, the helper
//! script and the MCP server. Each runs as its own process against a real
//! daemon, as it would in a sandbox.

mod common;

use std::fs;
use std::time::{Duration, Instant};

use common::*;
use pmq_rs::protocol::Status;
use serde_json::{Value, json};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_passes_on_output_and_exit_code() {
    require(&["bash"]);
    let daemon = start().await;
    let done = daemon.pmq(&["run", "echo hello; echo warn >&2"]).await;
    assert_eq!((code(&done), stdout(&done).as_str(), stderr(&done).as_str()), (0, "hello\nwarn\n", ""));

    let failed = daemon.pmq(&["run", "--id", "f1", "echo", "before;", "exit", "3"]).await;
    assert_eq!((code(&failed), stdout(&failed).as_str()), (3, "before\n"));
    assert!(stderr(&failed).starts_with("pmq-rs: f1 failed (exit 3) after "), "{}", stderr(&failed));

    let slow = daemon.pmq(&["run", "--timeout", "300ms", "sleep 30"]).await;
    assert_eq!(code(&slow), 124);
    assert!(stderr(&slow).contains(" timeout after "));

    // Flags after the command belong to the command.
    let flags = daemon.pmq(&["run", "ls", "-a", "--color=never", ".pmq/inbox.jsonl"]).await;
    assert_eq!((code(&flags), stdout(&flags).as_str()), (0, ".pmq/inbox.jsonl\n"));

    let options = daemon
        .pmq(&[
            "run",
            "--cwd",
            ".pmq",
            "--shell",
            "bash",
            "-e",
            "A=1",
            "--env",
            "B=two words",
            "--stdin",
            "in",
            "--preset",
            "ci",
            "echo \"$A $B $CI ${BASH_VERSION:+bash} $(basename \"$PWD\") $(cat)\"",
        ])
        .await;
    assert_eq!(stdout(&options), "1 two words true bash .pmq in\n");
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_can_print_its_output_in_other_ways() {
    let daemon = start().await;
    let command = "i=0; while [ $i -lt 3000 ]; do echo \"line $i\"; i=$((i+1)); done";
    let bounded = daemon.pmq(&["run", "--max-output", "300", command]).await;
    assert!(stdout(&bounded).len() <= 300 && stdout(&bounded).contains("bytes dropped here"));
    let full = daemon.pmq(&["run", "--max-output", "300", "--full", command]).await;
    assert_eq!(stdout(&full).lines().count(), 3000);
    let tail = daemon.pmq(&["run", "--max-output", "300", "--tail", "3", command]).await;
    assert_eq!(stdout(&tail), "line 2997\nline 2998\nline 2999\n");
    let follow = daemon.pmq(&["run", "--follow", "echo one; sleep 0.3; echo two"]).await;
    assert_eq!((code(&follow), stdout(&follow).as_str()), (0, "one\ntwo\n"));

    // With --split each stream goes where the command sent it.
    let split = daemon.pmq(&["run", "--split", "echo out; echo err >&2; exit 5"]).await;
    assert_eq!(code(&split), 5);
    assert_eq!(stdout(&split), "out\n");
    assert!(stderr(&split).starts_with("err\npmq-rs: "), "{}", stderr(&split));
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_script_file_runs_without_quoting() {
    require(&["bash"]);
    let daemon = start().await;
    let script = "#!/usr/bin/env bash\nlist=(\"a b\" 'c\"d')\nprintf '<%s>' \"${list[@]}\" \"$@\"\necho\n";
    fs::write(daemon.root.path().join("build.sh"), script).unwrap();
    let from_file = daemon.pmq(&["run", "-f", "build.sh", "x y", "--flag"]).await;
    assert_eq!((code(&from_file), stdout(&from_file).as_str()), (0, "<a b><c\"d><x y><--flag>\n"));
    let from_stdin =
        daemon.pmq_with_input(&["run", "--file", "-", "--shell", "sh"], "echo \"from 'stdin'\"\nexit 9\n").await;
    assert_eq!((code(&from_stdin), stdout(&from_stdin).as_str()), (9, "from 'stdin'\n"));
    let missing = daemon.pmq(&["run", "-f", "nope.sh"]).await;
    assert_eq!(code(&missing), 126);
    assert!(stderr(&missing).contains("cannot read nope.sh"));
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_returns_when_the_command_ends_or_the_wait_runs_out() {
    let daemon = start().await;
    let started = daemon.pmq(&["start", "--id", "bg1", "echo early; sleep 1.5; echo late; exit 6"]).await;
    assert_eq!((code(&started), stdout(&started).as_str()), (0, "bg1\n"));

    // Too short a wait: the output so far, and a code that says "not yet".
    let began = Instant::now();
    let early = daemon.pmq(&["wait", "bg1", "--timeout", "300ms"]).await;
    assert_eq!(code(&early), 123);
    assert_eq!(stdout(&early), "early\n");
    assert!(stderr(&early).contains("bg1 is still running after 300ms"), "{}", stderr(&early));
    assert!(began.elapsed() < Duration::from_millis(1200));
    assert!(!daemon.path("jobs/bg1.json").exists(), "the command must be left running");

    // A long enough wait returns as soon as it ends, not when the wait does.
    let began = Instant::now();
    let done = daemon.pmq(&["wait", "bg1", "--timeout", "30s", "--tail", "1"]).await;
    assert_eq!((code(&done), stdout(&done).as_str()), (6, "late\n"));
    assert!(began.elapsed() < Duration::from_secs(5), "{:?}", began.elapsed());
    // Waiting again is fine: the result is still there.
    assert_eq!(code(&daemon.pmq(&["wait", "bg1"]).await), 6);

    // run can give up waiting too.
    let run = daemon.pmq(&["run", "--id", "r1", "--wait", "200ms", "echo a; sleep 1; echo b"]).await;
    assert_eq!((code(&run), stdout(&run).as_str()), (123, "a\n"));
    let rest = daemon.pmq(&["wait", "r1"]).await;
    assert_eq!((code(&rest), stdout(&rest).as_str()), (0, "a\nb\n"));
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tail_logs_cancel_and_ps_follow_a_background_command() {
    let daemon = start().await;
    daemon
        .pmq(&["start", "--id", "srv", "i=0; while [ $i -lt 50 ]; do echo \"tick $i\"; i=$((i+1)); done; sleep 30"])
        .await;
    eventually("the output is there", || {
        fs::read_to_string(daemon.path("jobs/srv.log")).is_ok_and(|log| log.contains("tick 49"))
    })
    .await;

    let tail = daemon.pmq(&["tail", "-n", "2", "srv"]).await;
    assert_eq!((code(&tail), stdout(&tail).as_str()), (0, "tick 48\ntick 49\n"));
    assert!(stderr(&tail).starts_with("[srv running for "), "{}", stderr(&tail));
    assert_eq!(stdout(&daemon.pmq(&["tail", "srv"]).await).lines().count(), 40);
    assert_eq!(stdout(&daemon.pmq(&["logs", "srv"]).await).lines().count(), 50);

    let ps = stdout(&daemon.pmq(&["ps"]).await);
    assert!(ps.lines().next().unwrap().starts_with("ID"));
    assert!(ps.contains("srv  started") && ps.contains("[bg] i=0; while"), "{ps}");

    let status = daemon.pmq(&["status"]).await;
    assert_eq!(code(&status), 0);
    assert!(stdout(&status).contains("daemon   running, pid "));
    assert!(stdout(&status).contains("running  1\n  srv  bg"), "{}", stdout(&status));
    let raw = daemon.pmq(&["status", "--json"]).await;
    assert_eq!(serde_json::from_str::<Value>(&stdout(&raw)).unwrap()["running"], json!(["srv"]));

    let cancel = daemon.pmq(&["cancel", "srv"]).await;
    assert_eq!((code(&cancel), stdout(&cancel).as_str()), (0, "cancelling \"srv\", which was running\n"));
    assert_eq!(code(&daemon.pmq(&["wait", "srv"]).await), 125);
    let again = daemon.pmq(&["cancel", "srv"]).await;
    assert_eq!(code(&again), 1);
    assert!(stdout(&again).contains("has already ended"));
    assert!(stderr(&daemon.pmq(&["tail", "-n", "1", "srv"]).await).starts_with("[srv cancelled after "));
    assert_eq!(code(&daemon.pmq(&["logs", "nobody"]).await), 126);
    assert_eq!(code(&daemon.pmq(&["tail", "nobody"]).await), 126);

    // tail -f and logs -f end when the command does.
    daemon.pmq(&["start", "--id", "short", "echo a; sleep 0.4; echo b"]).await;
    eventually("it has begun", || daemon.path("jobs/short.log").exists()).await;
    assert_eq!(stdout(&daemon.pmq(&["logs", "-f", "short"]).await), "a\nb\n");
    assert_eq!(stdout(&daemon.pmq(&["tail", "-f", "short"]).await), "a\nb\n");
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_runs_commands_side_by_side() {
    let daemon = start().await;
    let began = Instant::now();
    let batch = daemon
        .pmq(&["batch", "--id", "b", "sleep 0.6; echo one", "sleep 0.6; echo two", "sleep 0.6; echo three"])
        .await;
    assert!(began.elapsed() < Duration::from_millis(1500), "three 0.6 s commands took {:?}", began.elapsed());
    assert_eq!(code(&batch), 0, "{}", stderr(&batch));
    let text = stdout(&batch);
    assert!(text.starts_with("==> b-1: sleep 0.6; echo one\none\n<== b-1 done after "), "{text}");
    assert!(text.contains("==> b-3: sleep 0.6; echo three\nthree\n<== b-3 done after "), "{text}");

    let mixed = daemon.pmq(&["batch", "echo fine", "echo broken; exit 2"]).await;
    assert_eq!(code(&mixed), 1);
    assert!(stdout(&mixed).contains("failed (exit 2)"));
    assert!(stderr(&mixed).contains("1 of 2 did not succeed"));

    let slow = daemon.pmq(&["batch", "--id", "s", "--wait", "300ms", "echo quick", "echo begun; sleep 30"]).await;
    assert_eq!(code(&slow), 123);
    assert!(
        stdout(&slow).contains("<== s-1 done after ") && stdout(&slow).contains("begun\n<== s-2 still running"),
        "{}",
        stdout(&slow)
    );
    daemon.pmq(&["cancel", "s-2"]).await;
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clients_need_a_daemon_and_say_so() {
    let daemon = start().await;
    daemon.pmq(&["run", "--id", "kept", "echo kept"]).await;
    let usage = daemon.pmq(&["run"]).await;
    assert_eq!(code(&usage), 126);
    assert_eq!(code(&daemon.pmq(&["wait"]).await), 126);
    assert_eq!(code(&daemon.pmq(&["run", "--timeout", "soon", "true"]).await), 126);
    assert_eq!(code(&daemon.pmq(&["run", "--shell", "fish", "true"]).await), 126);
    assert_eq!(code(&daemon.pmq(&["nonsense"]).await), 126);
    assert_eq!(code(&daemon.pmq(&["--no-such-flag"]).await), 2);
    assert_eq!(code(&daemon.pmq(&["run", "--help"]).await), 0);

    let root = daemon.stop().await;
    let run = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_pmq-rs")).args(args).current_dir(root.path()).output().unwrap()
    };
    for args in [&["run", "true"][..], &["start", "true"], &["cancel", "x"], &["wait", "nobody"], &["batch", "true"]] {
        let output = run(args);
        assert_eq!(code(&output), 126, "{args:?}");
        assert!(stderr(&output).contains("the pmq daemon is not running"), "{args:?}: {}", stderr(&output));
    }
    // What is already recorded can still be read.
    let kept = run(&["wait", "kept"]);
    assert_eq!((code(&kept), stdout(&kept).as_str()), (0, "kept\n"));
    assert_eq!(stdout(&run(&["logs", "kept"])), "kept\n");
    let status = run(&["status"]);
    assert_eq!(code(&status), 1);
    assert!(stdout(&status).contains("daemon   stopped"));
    assert_eq!(code(&run(&["--dir", "elsewhere", "status"])), 2, "serving flags come before no command");
    assert_eq!(code(&run(&["status", "--dir", "elsewhere"])), 126);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clean_works_with_and_without_a_daemon() {
    let daemon = start().await;
    daemon.pmq(&["run", "--id", "a", "echo a"]).await;
    daemon.pmq(&["start", "--id", "long", "sleep 30"]).await;
    eventually("it runs", || daemon.path("jobs/long.log").exists()).await;
    let refused = daemon.pmq(&["clean"]).await;
    assert_eq!(code(&refused), 1);
    assert!(stdout(&refused).starts_with("not cleaned: 1 running"));
    let forced = daemon.pmq(&["clean", "--force"]).await;
    assert_eq!(code(&forced), 0);
    assert!(stdout(&forced).starts_with("cleaned; epoch 1; old files are in archive/"), "{}", stdout(&forced));
    daemon.pmq(&["run", "--id", "a", "echo again"]).await;

    let root = daemon.stop().await;
    let run = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_pmq-rs")).args(args).current_dir(root.path()).output().unwrap()
    };
    let offline = run(&["clean", "--purge"]);
    assert_eq!((code(&offline), stdout(&offline).as_str()), (0, "cleaned; epoch 2\n"));
    assert_eq!(fs::read_to_string(root.path().join(".pmq/inbox.jsonl")).unwrap(), "");
    assert!(!root.path().join(".pmq/outbox.jsonl").exists());
    assert_eq!(fs::read_dir(root.path().join(".pmq/jobs")).unwrap().count(), 0);
    assert_eq!(fs::read_dir(root.path().join(".pmq/archive")).unwrap().count(), 1);
    let nowhere = run(&["clean", "--dir", "not-a-folder"]);
    assert_eq!(code(&nowhere), 126);
    // The next daemon carries on from that epoch.
    let daemon = start_in(root, |_| {}).await;
    assert!(stdout(&daemon.pmq(&["status"]).await).contains("epoch 2"));
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn presets_docs_and_version_print() {
    let daemon = start().await;
    fs::write(daemon.path("presets.json"), r#"{"compose": {"COMPOSE_FILE": "ci.yaml"}}"#).unwrap();
    let presets = stdout(&daemon.pmq(&["presets"]).await);
    assert!(
        presets.contains("compose\n  COMPOSE_FILE=ci.yaml\n") && presets.contains("quiet-npm\n  npm_config_"),
        "{presets}"
    );
    assert_eq!(stdout(&daemon.pmq(&["version"]).await), format!("pmq-rs {}\n", env!("CARGO_PKG_VERSION")));
    assert_eq!(stdout(&daemon.pmq(&["docs"]).await), include_str!("../README.md"));
    let help = stdout(&daemon.pmq(&["--help"]).await);
    for word in [
        "run",
        "start",
        "batch",
        "wait",
        "tail",
        "logs",
        "cancel",
        "ps",
        "status",
        "clean",
        "presets",
        "mcp",
        "docs",
        "--approve",
        "--allow",
    ] {
        assert!(help.contains(word), "help does not mention {word}:\n{help}");
    }
    daemon.stop().await;
}

// --- the helper script ---

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_helper_script_is_installed() {
    let daemon = start().await;
    let script = daemon.path("pmq.sh");
    assert_eq!(fs::read_to_string(&script).unwrap(), pmq_rs::daemon::HELPER_SCRIPT);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&script).unwrap().permissions().mode() & 0o111, 0o111);
    }
    let help = daemon.helper(&["help"]).await;
    assert_eq!(code(&help), 0);
    assert!(stdout(&help).starts_with("pmq.sh - run commands on the host"));
    assert_eq!(code(&daemon.helper(&[]).await), 126);
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_helper_script_runs_commands() {
    require(&["bash"]);
    let daemon = start().await;
    let run = daemon.helper(&["run", "echo hello; exit 4"]).await;
    assert_eq!((code(&run), stdout(&run).as_str()), (4, "hello\n"));

    // Whatever the command contains reaches the host unchanged.
    let awkward = "printf '%s\\n' \"a \\\"b\\\" \\\\ c\" 'tab\there' '$HOME `x`'";
    let direct = std::process::Command::new("sh").args(["-c", awkward]).output().unwrap();
    let through = daemon.helper(&["run", awkward]).await;
    assert_eq!((code(&through), stdout(&through)), (0, stdout(&direct)));
    let lines = daemon.helper(&["run", "echo one\necho two"]).await;
    assert_eq!(stdout(&lines), "one\ntwo\n");

    fs::create_dir(daemon.root.path().join("sub")).unwrap();
    let options = daemon
        .helper(&[
            "run",
            "-t",
            "5s",
            "-d",
            "sub",
            "-i",
            "JestA",
            "-s",
            "bash",
            "-p",
            "ci",
            "-p",
            "quiet-npm",
            "echo \"$(basename \"$PWD\") $CI $npm_config_loglevel ${BASH_VERSION:+bash}\"",
        ])
        .await;
    assert_eq!(stdout(&options), "sub true error bash\n");
    assert!(stderr(&options).contains("using id 'jesta'"), "{}", stderr(&options));
    assert_eq!(daemon.result("jesta").await.status, Status::Done);
    let bad_id = daemon.helper(&["run", "-i", "a/b", "true"]).await;
    assert_eq!(code(&bad_id), 126);

    let slow = daemon.helper(&["run", "-t", "300ms", "sleep 30"]).await;
    assert_eq!(code(&slow), 124);
    let bad = daemon.helper(&["run", "-d", "nowhere", "true"]).await;
    assert_eq!(code(&bad), 126);
    assert!(stderr(&bad).contains("bad \"cwd\""), "{}", stderr(&bad));

    // A script file, with arguments.
    fs::write(
        daemon.root.path().join("s.sh"),
        "#!/bin/bash\nq=(\"it's\" \"two words\")\nprintf '[%s]' \"${q[@]}\" \"$@\"\necho\n",
    )
    .unwrap();
    let script = daemon.helper(&["run", "-f", "s.sh", "an arg", "\"q\""]).await;
    assert_eq!((code(&script), stdout(&script).as_str()), (0, "[it's][two words][an arg][\"q\"]\n"));
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_helper_script_follows_background_commands() {
    let daemon = start().await;
    let started = daemon.helper(&["start", "-i", "bg1", "echo early; sleep 2; echo late; exit 6"]).await;
    assert_eq!((code(&started), stdout(&started).as_str()), (0, "bg1\n"));
    eventually("it has begun", || fs::read_to_string(daemon.path("jobs/bg1.log")).is_ok_and(|log| log == "early\n"))
        .await;

    let tail = daemon.helper(&["tail", "-n", "5", "bg1"]).await;
    assert_eq!((code(&tail), stdout(&tail).as_str(), stderr(&tail).as_str()), (0, "early\n", "[bg1: still running]\n"));
    let early = daemon.helper(&["wait", "-w", "1", "bg1"]).await;
    assert_eq!((code(&early), stdout(&early).as_str()), (123, "early\n"));
    assert!(stderr(&early).contains("'bg1' is still running after 1s"));
    let done = daemon.helper(&["wait", "-w", "1m", "bg1"]).await;
    assert_eq!((code(&done), stdout(&done).as_str()), (6, "early\nlate\n"));
    assert_eq!(stdout(&daemon.helper(&["output", "bg1"]).await), "early\nlate\n");
    assert_eq!(stderr(&daemon.helper(&["tail", "bg1"]).await), "[bg1: failed]\n");
    assert_eq!(code(&daemon.helper(&["wait", "-w", "soon", "bg1"]).await), 126);

    daemon.helper(&["start", "-i", "srv", "sleep 30"]).await;
    eventually("it runs", || daemon.path("jobs/srv.log").exists()).await;
    let status = daemon.helper(&["status"]).await;
    assert_eq!(serde_json::from_str::<Value>(&stdout(&status)).unwrap()["running"], json!(["srv"]));
    let cancel = daemon.helper(&["cancel", "srv"]).await;
    assert_eq!((code(&cancel), stdout(&cancel).as_str()), (0, "cancelling \"srv\", which was running\n"));
    assert_eq!(code(&daemon.helper(&["wait", "srv"]).await), 125);
    assert_eq!(code(&daemon.helper(&["cancel", "srv"]).await), 1);

    let clean = daemon.helper(&["clean"]).await;
    assert_eq!(code(&clean), 0);
    assert!(stdout(&clean).starts_with("cleaned; epoch 1; old files are in archive/"), "{}", stdout(&clean));

    let root = daemon.stop().await;
    let stopped =
        std::process::Command::new("sh").arg(root.path().join(".pmq/pmq.sh")).args(["run", "true"]).output().unwrap();
    assert_eq!(code(&stopped), 126);
    assert!(stderr(&stopped).contains("daemon is not running"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_helper_script_bounds_long_output() {
    let daemon = start().await;
    let long =
        daemon.helper(&["run", "-i", "long", "head -c 200000 /dev/zero | tr '\\0' 'x'; echo; echo the end"]).await;
    let text = stdout(&long);
    assert!(text.len() < 70_000, "{}", text.len());
    assert!(text.contains("bytes dropped here; full output in jobs/long.log]") && text.ends_with("the end\n"));
    assert_eq!(stdout(&daemon.helper(&["output", "long"]).await).len(), 200_009);
    daemon.stop().await;
}

/// A folder that holds links to these programs and nothing else: what the
/// helper script finds in a bare sandbox.
fn folder_with(tools: &[&str]) -> tempfile::TempDir {
    let folder = tempfile::tempdir().unwrap();
    for tool in tools {
        let program = fs::canonicalize(find_program(tool).unwrap()).unwrap();
        std::os::unix::fs::symlink(program, folder.path().join(tool)).unwrap();
    }
    folder
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_helper_script_takes_no_tool_for_granted() {
    // Everything it runs besides sh itself. `date`, `head` and `dd` are
    // used if they are there and done without if they are not.
    let needed = ["sed", "awk", "grep", "tr", "sleep", "wc", "cat", "tail"];
    require(&needed);
    let daemon = start().await;

    // With these and nothing else on PATH every command works, so the list
    // is complete.
    let bare = folder_with(&needed);
    let helper = async |args: &[&str]| daemon.helper_with_tools(Some(bare.path()), args).await;
    let run = helper(&["run", "-i", "bare1", "echo 'in a \"bare\" sandbox'; exit 3"]).await;
    assert_eq!((code(&run), stdout(&run).as_str(), stderr(&run).as_str()), (3, "in a \"bare\" sandbox\n", ""));
    let long = helper(&["run", "-i", "bare2", "head -c 200000 /dev/zero | tr '\\0' 'x'; echo; echo the end"]).await;
    assert!(stdout(&long).ends_with("the end\n"), "long output still arrives without head and dd");
    assert_eq!(code(&helper(&["start", "-i", "bare3", "echo begun; sleep 30"]).await), 0);
    eventually("it has begun", || fs::read_to_string(daemon.path("jobs/bare3.log")).is_ok_and(|log| log == "begun\n"))
        .await;
    assert_eq!(stdout(&helper(&["tail", "bare3"]).await), "begun\n");
    assert_eq!(stdout(&helper(&["output", "bare3"]).await), "begun\n");
    // Without `date`, the wait is timed with awk.
    let early = helper(&["wait", "-w", "1", "bare3"]).await;
    assert_eq!((code(&early), stdout(&early).as_str()), (123, "begun\n"));
    assert!(stdout(&helper(&["status"]).await).contains("\"bare3\""));
    assert_eq!(code(&helper(&["cancel", "bare3"]).await), 0);
    assert_eq!(code(&helper(&["wait", "bare3"]).await), 125);
    assert!(stdout(&helper(&["help"]).await).starts_with("pmq.sh - run commands on the host"));
    assert!(stdout(&helper(&["clean"]).await).starts_with("cleaned; epoch 1"));

    // Without one of them, a command that needs it says which one is
    // missing, before it sends anything.
    let commands: [(&[&str], &[&str]); 7] = [
        (&["run", "echo never >> ran.txt"], &["sed", "awk", "grep", "tr", "sleep", "wc", "cat", "tail"]),
        (&["start", "echo never >> ran.txt"], &["sed", "awk", "grep", "tr"]),
        (&["wait", "bare1"], &["sed", "grep", "sleep", "awk", "wc", "tr", "cat", "tail"]),
        (&["tail", "bare1"], &["sed", "tail"]),
        (&["output", "bare1"], &["cat"]),
        (&["cancel", "bare1"], &["sed", "awk", "grep", "sleep"]),
        (&["status"], &["grep", "cat"]),
    ];
    let inbox = fs::read_to_string(daemon.path("inbox.jsonl")).unwrap();
    for (command, tools) in commands {
        for missing in tools {
            let rest: Vec<&str> = needed.iter().copied().filter(|tool| tool != missing).collect();
            let folder = folder_with(&rest);
            let output = daemon.helper_with_tools(Some(folder.path()), command).await;
            assert_eq!(code(&output), 126, "{command:?} without {missing}: {}", stderr(&output));
            let said = format!("pmq.sh: '{missing}' is not installed here and 'pmq.sh {}' needs it", command[0]);
            assert!(stderr(&output).starts_with(&said), "{command:?} without {missing}: {}", stderr(&output));
            assert_eq!(stdout(&output), "");
        }
    }
    assert_eq!(fs::read_to_string(daemon.path("inbox.jsonl")).unwrap(), inbox, "nothing was sent");
    assert!(!daemon.root.path().join("ran.txt").exists());
    // Help needs nothing at all.
    let nothing = folder_with(&[]);
    let help = daemon.helper_with_tools(Some(nothing.path()), &["help"]).await;
    assert_eq!(code(&help), 0);
    assert!(stdout(&help).starts_with("pmq.sh - run commands on the host"), "{}", stdout(&help));
    daemon.stop().await;
}

// --- the MCP server ---

/// Sends requests to `pmq-rs mcp` and returns its answers by id.
async fn mcp(daemon: &Harness, requests: &[Value]) -> Vec<Value> {
    let input: String = requests.iter().map(|request| format!("{request}\n")).collect();
    let output = daemon.pmq_with_input(&["mcp"], &input).await;
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    stdout(&output).lines().map(|line| serde_json::from_str(line).unwrap()).collect()
}

fn call(id: u64, tool: &str, arguments: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": tool, "arguments": arguments}})
}

fn text_of(answer: &Value) -> (String, bool) {
    (
        answer["result"]["content"][0]["text"].as_str().unwrap().to_string(),
        answer["result"]["isError"].as_bool().unwrap(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_mcp_server_shakes_hands() {
    let daemon = start().await;
    let answers = mcp(
        &daemon,
        &[
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26", "capabilities": {}}}),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            json!({"jsonrpc": "2.0", "id": "two", "method": "ping"}),
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"}),
            json!({"jsonrpc": "2.0", "id": 4, "method": "resources/list"}),
            json!("not a request"),
        ],
    )
    .await;
    assert_eq!(answers.len(), 5, "a notification gets no answer: {answers:?}");
    assert_eq!(answers[0]["id"], 1);
    assert_eq!(answers[0]["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(answers[0]["result"]["serverInfo"]["name"], "pmq-rs");
    assert!(answers[0]["result"]["capabilities"]["tools"].is_object());
    assert_eq!(answers[1], json!({"jsonrpc": "2.0", "id": "two", "result": {}}));
    let tools: Vec<&str> =
        answers[2]["result"]["tools"].as_array().unwrap().iter().map(|tool| tool["name"].as_str().unwrap()).collect();
    assert_eq!(tools, ["run", "start", "batch", "wait", "output", "cancel", "status", "clean"]);
    for tool in answers[2]["result"]["tools"].as_array().unwrap() {
        assert_eq!(tool["inputSchema"]["type"], "object", "{tool}");
        assert!(tool["description"].as_str().unwrap().len() > 20);
    }
    assert_eq!(answers[3]["error"]["code"], -32601);
    assert_eq!(answers[4]["error"]["code"], -32700);
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_mcp_tools_run_follow_and_stop_commands() {
    require(&["bash"]);
    let daemon = start().await;
    let answers = mcp(
        &daemon,
        &[
            call(1, "run", json!({"command": "echo hello; exit 3"})),
            call(
                2,
                "run",
                json!({"script": "#!/bin/bash\na=(\"x y\")\necho \"${a[0]} $1\"\n", "args": ["z"], "preset": "ci"}),
            ),
            call(3, "run", json!({"command": "echo out; echo err >&2", "split": true})),
            call(4, "run", json!({"command": "echo a; sleep 30", "wait_seconds": 1})),
            call(5, "run", json!({})),
            call(6, "batch", json!({"commands": ["sleep 0.3; echo one", "echo two; exit 1"]})),
            call(7, "status", json!({})),
            call(8, "nonsense", json!({})),
            call(9, "wait", json!({})),
        ],
    )
    .await;
    let (text, failed) = text_of(&answers[0]);
    assert!(failed && text.starts_with("hello\n[m-") && text.contains(": failed, exit 3, "), "{text}");
    assert_eq!(text_of(&answers[1]).0.lines().next().unwrap(), "x y z");
    let (text, failed) = text_of(&answers[2]);
    assert!(!failed && text.starts_with("--- stdout ---\nout\n--- stderr ---\nerr\n[m-"), "{text}");
    let (text, failed) = text_of(&answers[3]);
    assert!(!failed && text.starts_with("a\n[m-") && text.contains("still running after 1s"), "{text}");
    let running = text.split(['[', ':']).nth(1).unwrap().to_string();
    assert_eq!(text_of(&answers[4]), ("pmq: \"command\" or \"script\" is required".to_string(), true));
    let (text, failed) = text_of(&answers[5]);
    assert!(
        failed && text.contains("==> sleep 0.3; echo one\none\n[") && text.contains("==> echo two; exit 1\ntwo\n["),
        "{text}"
    );
    let (text, failed) = text_of(&answers[6]);
    assert!(
        !failed
            && text.contains("host: ")
            && text.contains("presets: ci, quiet-npm")
            && text.contains("running now:\n"),
        "{text}"
    );
    assert!(text.contains(&running));
    assert!(text_of(&answers[7]).1);
    assert_eq!(text_of(&answers[8]), ("pmq: \"id\" is required".to_string(), true));

    let answers = mcp(
        &daemon,
        &[
            call(1, "output", json!({"id": running, "tail_lines": 5})),
            call(2, "wait", json!({"id": running, "wait_seconds": 1})),
            call(3, "cancel", json!({"id": running})),
            call(4, "wait", json!({"id": running})),
            call(5, "start", json!({"command": "echo started"})),
            call(6, "output", json!({"id": "nobody"})),
            call(7, "clean", json!({"force": true})),
        ],
    )
    .await;
    assert_eq!(text_of(&answers[0]), (format!("a\n[{running}: still running]"), false));
    assert!(text_of(&answers[1]).0.contains("still running after 1s"));
    assert!(text_of(&answers[2]).0.contains("which was running"));
    let (text, failed) = text_of(&answers[3]);
    assert!(failed && text.contains(": cancelled, "), "{text}");
    assert!(text_of(&answers[4]).0.contains("started in the background"));
    assert!(text_of(&answers[5]).1);
    let (text, failed) = text_of(&answers[6]);
    assert!(!failed && text.starts_with("pmq: cleaned; epoch 1"), "{text}");
    daemon.stop().await;
}
