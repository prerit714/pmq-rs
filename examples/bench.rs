//! Measures how fast a pmq daemon and its client are, through the files a
//! caller uses. With `--go PATH` the original pmq is measured the same way.
//!
//!   cargo run --release --example bench
//!   cargo run --release --example bench -- --go /path/to/pmq
//!
//! It needs the release build of pmq-rs (`cargo build --release`) and `sh`.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Program {
    name: &'static str,
    path: PathBuf,
    /// Flags that serve a folder without the TUI.
    serve: fn(&Path) -> Vec<String>,
    /// Flags that name the folder for a client command.
    dir: fn(&Path) -> Vec<String>,
}

fn text(path: &Path) -> String {
    path.display().to_string()
}

fn wait_for(what: &str, limit: Duration, mut done: impl FnMut() -> bool) -> Duration {
    let began = Instant::now();
    while !done() {
        assert!(began.elapsed() < limit, "gave up waiting for {what}");
        std::thread::sleep(Duration::from_micros(200));
    }
    began.elapsed()
}

impl Program {
    fn start(&self, dir: &Path) -> Child {
        let child = Command::new(&self.path)
            .args((self.serve)(dir))
            .current_dir(dir.parent().unwrap())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(if std::env::var_os("BENCH_DEBUG").is_some() { Stdio::inherit() } else { Stdio::null() })
            .spawn()
            .unwrap_or_else(|error| panic!("cannot start {}: {error}", self.path.display()));
        let pid = format!("\"pid\": {}", child.id());
        wait_for("the daemon", Duration::from_secs(60), || {
            fs::read_to_string(dir.join("status.json"))
                .is_ok_and(|status| status.contains(&pid) && status.contains("\"state\": \"running\""))
        });
        child
    }

    fn stop(&self, mut child: Child, dir: &Path) {
        #[cfg(unix)]
        unsafe {
            libc::kill(child.id() as i32, libc::SIGTERM);
        }
        #[cfg(not(unix))]
        let _ = child.kill();
        let _ = child.wait();
        let _ = dir;
    }
}

fn submit(dir: &Path, lines: &str) {
    let mut inbox = OpenOptions::new().append(true).create(true).open(dir.join("inbox.jsonl")).unwrap();
    inbox.write_all(lines.as_bytes()).unwrap();
}

fn millis(duration: Duration) -> String {
    format!("{:.1} ms", duration.as_secs_f64() * 1000.0)
}

fn measure(program: &Program) -> Vec<(String, String)> {
    let mut rows = Vec::new();
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join(".pmq");
    let daemon = program.start(&dir);
    let done = |id: &str| dir.join("jobs").join(format!("{id}.json")).exists();

    // One command after a quiet spell: what a caller pays who thinks between
    // commands.
    let mut cold = Vec::new();
    for n in 0..5 {
        std::thread::sleep(Duration::from_secs(4));
        let id = format!("cold{n}");
        submit(&dir, &format!("{{\"id\":\"{id}\",\"cmd\":\"true\"}}\n"));
        cold.push(wait_for(&id, Duration::from_secs(30), || done(&id)));
    }
    cold.sort();
    rows.push(("one command, daemon idle (median of 5)".to_string(), millis(cold[2])));

    // One after another, each sent when the one before has its result.
    let mut warm = Vec::new();
    for n in 0..100 {
        let id = format!("warm{n}");
        submit(&dir, &format!("{{\"id\":\"{id}\",\"cmd\":\"true\"}}\n"));
        warm.push(wait_for(&id, Duration::from_secs(30), || done(&id)));
    }
    warm.sort();
    rows.push(("100 commands in a row, each (median)".to_string(), millis(warm[50])));
    rows.push(("100 commands in a row, each (slowest)".to_string(), millis(warm[99])));

    // A thousand at once.
    let burst: String = (0..1000).map(|n| format!("{{\"id\":\"burst{n}\",\"cmd\":\"true\"}}\n")).collect();
    submit(&dir, &burst);
    let took = wait_for("the burst", Duration::from_secs(300), || done("burst999"));
    rows.push(("1000 commands sent at once, all".to_string(), millis(took)));

    // The client program, start to finish.
    let mut client = Vec::new();
    for _ in 0..50 {
        let began = Instant::now();
        let status = Command::new(&program.path)
            .arg("run")
            .args((program.dir)(&dir))
            .arg("true")
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
        client.push(began.elapsed());
    }
    client.sort();
    rows.push(("`run true` from the command line (median of 50)".to_string(), millis(client[25])));
    let mut version = Vec::new();
    for _ in 0..200 {
        let began = Instant::now();
        Command::new(&program.path).arg("version").stdout(Stdio::null()).status().unwrap();
        version.push(began.elapsed());
    }
    version.sort();
    rows.push(("start-up of the program (`version`, median of 200)".to_string(), millis(version[100])));
    program.stop(daemon, &dir);

    // Starting again on a long history: 10,000 finished requests with a
    // kilobyte of output each.
    let output = "x".repeat(1000);
    let mut inbox = String::new();
    let mut outbox = String::new();
    for n in 0..10_000 {
        inbox.push_str(&format!("{{\"id\":\"old{n}\",\"cmd\":\"echo {n}\"}}\n"));
        outbox.push_str(&format!("{{\"id\":\"old{n}\",\"status\":\"started\",\"output_file\":\"jobs/old{n}.log\",\"time\":\"2026-01-01T00:00:00Z\"}}\n"));
        outbox.push_str(&format!("{{\"id\":\"old{n}\",\"status\":\"done\",\"exit\":0,\"duration_ms\":5,\"output\":\"{output}\",\"truncated\":false,\"output_bytes\":1000,\"output_file\":\"jobs/old{n}.log\",\"time\":\"2026-01-01T00:00:00Z\"}}\n"));
    }
    submit(&dir, &inbox);
    OpenOptions::new().append(true).open(dir.join("outbox.jsonl")).unwrap().write_all(outbox.as_bytes()).unwrap();
    let mut restarts = Vec::new();
    for n in 0..5 {
        let began = Instant::now();
        let daemon = program.start(&dir);
        // It is ready when it has answered something new.
        let id = format!("after{n}");
        submit(&dir, &format!("{{\"id\":\"{id}\",\"cmd\":\"true\"}}\n"));
        wait_for(&id, Duration::from_secs(120), || done(&id));
        restarts.push(began.elapsed());
        program.stop(daemon, &dir);
    }
    restarts.sort();
    rows.push(("restart on 10,000 old requests, to first new result (median of 5)".to_string(), millis(restarts[2])));
    rows.push((
        "size of the program".to_string(),
        format!("{:.1} MB", fs::metadata(&program.path).unwrap().len() as f64 / 1e6),
    ));
    rows
}

fn main() {
    let mut arguments = std::env::args().skip(1);
    let mut go = None;
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--go" => go = Some(PathBuf::from(arguments.next().expect("--go needs the path of the pmq program"))),
            other => panic!("unknown argument {other}; the only one is --go PATH"),
        }
    }
    // Nothing is taken for granted: say plainly what is missing.
    let rust = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/release/pmq-rs");
    assert!(rust.is_file(), "{} is missing; run `cargo build --release` first", rust.display());
    assert!(
        pmq_rs::platform::find_program("sh").is_some(),
        "the benchmark runs commands with `sh`, which was not found on PATH"
    );
    let mut programs = vec![Program {
        name: "pmq-rs",
        path: rust,
        serve: |dir| vec!["--no-tui".into(), "--dir".into(), text(dir)],
        dir: |dir| vec!["--dir".into(), text(dir)],
    }];
    if let Some(path) = go {
        assert!(path.is_file(), "{} is not a file; build pmq with `go build` and pass its path", path.display());
        programs.push(Program {
            name: "pmq (Go)",
            path,
            serve: |dir| vec!["-no-tui".into(), "-dir".into(), text(dir)],
            dir: |dir| vec!["-dir".into(), text(dir)],
        });
    }
    let results: Vec<Vec<(String, String)>> = programs.iter().map(measure).collect();
    print!("| What |");
    for program in &programs {
        print!(" {} |", program.name);
    }
    println!();
    println!("| --- |{}", " ---: |".repeat(programs.len()));
    for row in 0..results[0].len() {
        print!("| {} |", results[0][row].0);
        for result in &results {
            print!(" {} |", result[row].1);
        }
        println!();
    }
}
