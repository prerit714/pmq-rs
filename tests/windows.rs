#![cfg(windows)]
//! What is particular to Windows: PowerShell and cmd as shells, and the Job
//! Object that kills a command with everything it started.

mod common;

use std::process::Command;
use std::time::{Duration, Instant};

use common::*;
use pmq_rs::protocol::Status;
use pmq_rs::shell::Shell;
use serde_json::json;

/// A daemon whose commands run in Windows PowerShell, the default there.
/// PowerShell takes a while to start, so the time limit is generous.
async fn powershell() -> Harness {
    start_with(|config| config.timeout = Duration::from_secs(60)).await
}

fn image_running(image: &str) -> bool {
    let output = Command::new("tasklist").args(["/FI", &format!("IMAGENAME eq {image}"), "/FO", "CSV", "/NH"]).output();
    output.is_ok_and(|output| String::from_utf8_lossy(&output.stdout).to_lowercase().contains(&image.to_lowercase()))
}

async fn until_image_gone(image: &str) {
    let began = Instant::now();
    while image_running(image) {
        if began.elapsed() > Duration::from_secs(5) {
            let _ = Command::new("taskkill").args(["/F", "/IM", image]).status();
            panic!("{image} is still running");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn powershell_output_is_clean() {
    let daemon = powershell().await;
    daemon.send(json!({"id": "a", "cmd": "echo hello"}));
    let result = daemon.result("a").await;
    assert_eq!((result.status, result.output.as_str()), (Status::Done, "hello\r\n"));
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn powershell_exit_codes_come_through() {
    let daemon = powershell().await;
    let cases = [
        ("native", "cmd /c exit 3", Status::Failed, 3),
        ("explicit", "exit 3", Status::Failed, 3),
        ("explicit-wins", "cmd /c exit 3; exit 7", Status::Failed, 7),
        ("earlier-native", "cmd /c exit 3; echo done", Status::Done, 0),
        ("native-ok", "cmd /c exit 0", Status::Done, 0),
        ("throw", "throw 'bad'", Status::Failed, 1),
    ];
    for (id, command, _, _) in cases {
        daemon.send(json!({"id": id, "cmd": command}));
    }
    for (id, command, status, exit) in cases {
        let result = daemon.result(id).await;
        assert_eq!((result.status, result.exit), (status, exit), "{id}: {command}\n{}", result.output);
    }
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn powershell_keeps_unicode_whole() {
    let wanted = "héllo ₹ 日本語 ✓";
    let daemon = powershell().await;
    daemon.send(json!({"id": "ps", "cmd": format!("Write-Output '{wanted}'")}));
    daemon.send(json!({"id": "native", "cmd": format!("cmd /c \"echo {wanted}\"")}));
    assert_eq!(daemon.result("ps").await.output, format!("{wanted}\r\n"));
    assert_eq!(daemon.result("native").await.output, format!("{wanted}\r\n"));
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn powershell_errors_are_plain_text() {
    let daemon = powershell().await;
    daemon.send(json!({"id": "unknown", "cmd": "definitely-not-a-command"}));
    daemon.send(json!({"id": "mixed", "cmd": "cmd /c \"echo out & echo err 1>&2\""}));
    // An error that does not stop the script does not fail the command.
    daemon.send(json!({"id": "nonterm", "cmd": "Write-Error 'boom'; 'after'"}));
    let unknown = daemon.result("unknown").await;
    assert_eq!(unknown.status, Status::Failed);
    assert!(unknown.output.contains("is not recognized"), "{}", unknown.output);
    assert_eq!(daemon.result("mixed").await.output, "out \r\nerr \r\n");
    let nonterm = daemon.result("nonterm").await;
    assert_eq!(nonterm.status, Status::Done);
    assert!(nonterm.output.contains("boom") && nonterm.output.ends_with("after\r\n"), "{}", nonterm.output);
    for line in daemon.outbox() {
        let output = line["output"].as_str().unwrap_or("");
        assert!(!output.contains("CLIXML") && !output.contains("<Objs"), "{line}");
    }
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_mid_command_is_recorded_and_the_queue_goes_on() {
    let mut daemon = powershell().await;
    daemon.send(json!({"id": "a", "cmd": "'begun'; Start-Sleep 60"}));
    daemon.send(json!({"id": "b", "cmd": "echo b"}));
    daemon.until("a", Status::Started).await;
    // Let PowerShell start.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let began = Instant::now();
    let root = daemon.stop().await;
    assert!(began.elapsed() < Duration::from_secs(5), "stopping took {:?}", began.elapsed());
    let daemon = start_in(root, |config| config.timeout = Duration::from_secs(60)).await;
    assert_eq!(daemon.result("b").await.status, Status::Done);
    let interrupted = daemon.result("a").await;
    assert_eq!((interrupted.status, interrupted.exit), (Status::Interrupted, -1));
    assert_eq!(daemon.statuses("a"), ["started", "interrupted"]);
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cmd_is_a_shell_too() {
    let daemon = start_with(|config| config.shell = Shell::Cmd).await;
    daemon.send(json!({"id": "a", "cmd": "echo \"a b\" & exit /b 4"}));
    let result = daemon.result("a").await;
    assert_eq!((result.status, result.exit, result.output.as_str()), (Status::Failed, 4, "\"a b\" \r\n"));
    // A request may also ask for it by name, and for a script file.
    let daemon2 = daemon;
    daemon2.send(json!({"id": "b", "cmd": "echo from cmd", "shell": "cmd"}));
    assert_eq!(daemon2.result("b").await.output, "from cmd\r\n");
    daemon2.send(json!({"id": "c", "script": "@echo off\r\necho script %1\r\nexit /b 2\r\n", "args": ["arg"]}));
    let script = daemon2.result("c").await;
    assert_eq!((script.exit, script.output.as_str()), (2, "script arg\r\n"), "{script:?}");
    daemon2.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_powershell_script_runs_from_a_file() {
    let daemon = powershell().await;
    daemon.send(json!({"id": "s", "script": "param($name)\n$list = @('a b', \"c'd\")\n\"$($list -join '|')|$name\"\nexit 5\n", "args": ["x y"]}));
    let result = daemon.result("s").await;
    assert_eq!((result.exit, result.output.as_str()), (5, "a b|c'd|x y\r\n"), "{result:?}");
    daemon.stop().await;
}

/// The three tests that look for ping.exe run one after another: they could
/// not tell each other's apart.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_killed_command_takes_everything_it_started_with_it() {
    assert!(!image_running("PING.EXE"), "another ping.exe is running; this test cannot tell them apart");

    // A time limit kills the whole tree.
    let daemon = start_with(|config| config.timeout = Duration::from_secs(3)).await;
    daemon.send(json!({"id": "tree", "cmd": "cmd /c \"ping -n 900 127.0.0.1 >NUL\""}));
    let result = daemon.result("tree").await;
    assert_eq!((result.status, result.exit), (Status::Timeout, -1));
    until_image_gone("PING.EXE").await;
    daemon.stop().await;

    // A child detached with Start-Process is outside the process tree, so
    // only the Job Object can reach it.
    let daemon = powershell().await;
    daemon.send(json!({"id": "detached", "timeout": "4s", "cmd": "Start-Process ping -ArgumentList '-n 900 127.0.0.1' -WindowStyle Hidden; 'begun'; Start-Sleep 60"}));
    assert_eq!(daemon.result("detached").await.status, Status::Timeout);
    until_image_gone("PING.EXE").await;

    // But when the command ends normally, what it started keeps running.
    daemon.send(json!({"id": "left", "cmd": "Start-Process ping -ArgumentList '-n 900 127.0.0.1' -WindowStyle Hidden; 'begun'"}));
    let result = daemon.result("left").await;
    assert_eq!(result.status, Status::Done, "{}", result.output);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(image_running("PING.EXE"), "the detached child should outlive a command that ended normally");
    let _ = Command::new("taskkill").args(["/F", "/IM", "PING.EXE"]).status();
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_command_line_program_works_on_windows() {
    let daemon = powershell().await;
    let run = daemon.pmq(&["run", "echo hello; exit 3"]).await;
    assert_eq!((code(&run), stdout(&run).as_str()), (3, "hello\r\n"));
    let started = daemon.pmq(&["start", "--id", "bg1", "'begun'; Start-Sleep 60"]).await;
    assert_eq!(stdout(&started).trim(), "bg1");
    let early = daemon.pmq(&["wait", "bg1", "--timeout", "3s"]).await;
    assert_eq!(code(&early), 123, "{}", stderr(&early));
    assert_eq!(code(&daemon.pmq(&["cancel", "bg1"]).await), 0);
    assert_eq!(code(&daemon.pmq(&["wait", "bg1"]).await), 125);
    assert!(stdout(&daemon.pmq(&["status"]).await).contains("daemon   running"));
    daemon.stop().await;
}
