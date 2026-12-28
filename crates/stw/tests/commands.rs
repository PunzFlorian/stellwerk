//! `stw claim --wait`, `stw wait` and `stw flash` as processes, against the real stellwerkd
//! on fake hardware: what goes to stdout, exit codes, and a client that is killed.

use std::path::PathBuf;
use std::process::{Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use stellwerkd::fake::{Behaviour, Fake, TIMING};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};

const B: &str = "02:00:00:00:00:01";
/// Generous, for loaded CI machines; waits end as soon as their condition holds.
const DEADLINE: Duration = Duration::from_secs(20);

struct Daemon {
    fake: Fake,
    socket: PathBuf,
    /// `$XDG_CONFIG_HOME`; not there unless a test writes names.
    config: PathBuf,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.socket);
        let _ = std::fs::remove_dir_all(self.socket.with_extension("ports"));
        let _ = std::fs::remove_dir_all(&self.config);
    }
}

/// Serve one attached board on a fresh socket.
async fn start() -> Daemon {
    static N: AtomicU32 = AtomicU32::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    // With a space and a quote, for the command that `stw mcp` prints.
    let socket = std::env::temp_dir().join(format!("stw wait's {}-{n}", std::process::id()));
    let _ = std::fs::remove_file(&socket);
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let fake = Fake::default();
    fake.world().devices = vec![(B.into(), 1, Behaviour::Ok)];
    let stop = std::future::pending();
    tokio::spawn(stellwerkd::serve(
        listener,
        fake.clone(),
        TIMING,
        true,
        false,
        stop,
    ));
    let config = socket.with_extension("config");
    let _ = std::fs::remove_dir_all(&config);
    let d = Daemon {
        fake,
        socket,
        config,
    };
    d.until("attached").await;
    d
}

impl Daemon {
    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_stw"));
        c.args(args).env("STELLWERK_SOCKET", &self.socket);
        c.env("XDG_CONFIG_HOME", &self.config);
        c.kill_on_drop(true);
        c
    }

    async fn stw(&self, args: &[&str]) -> Output {
        self.command(args).output().await.unwrap()
    }

    /// Claim the board; returns the token.
    async fn claim(&self, args: &[&str]) -> String {
        let o = self.stw(&[&["claim", B][..], args].concat()).await;
        assert!(o.status.success(), "{o:?}");
        String::from_utf8(o.stdout).unwrap().trim_end().to_owned()
    }

    async fn release(&self, token: &str) {
        let o = self.stw(&["release", B, "--token", token]).await;
        assert!(o.status.success(), "{o:?}");
    }

    /// Wait until `stw discover` shows `text`.
    async fn until(&self, text: &str) {
        let shown = async {
            loop {
                let out = self.stw(&["discover"]).await.stdout;
                if String::from_utf8(out).unwrap().contains(text) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(DEADLINE, shown).await.expect(text);
    }

    /// Start `stw claim --wait` as `waiter`; returns once it is in line.
    async fn waiter(&self) -> (Child, Lines<BufReader<ChildStderr>>) {
        let mut child = self
            .command(&["claim", "--wait", B, "--holder", "waiter"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stderr = BufReader::new(child.stderr.take().unwrap()).lines();
        let line = tokio::time::timeout(DEADLINE, stderr.next_line()).await;
        let line = line.unwrap().unwrap().unwrap();
        assert!(line.starts_with("stw: busy, held by alice ("), "{line}");
        assert!(line.ends_with("; waiting, place 1 in line"), "{line}");
        (child, stderr)
    }
}

async fn signal(child: &Child, signal: &str) {
    let pid = child.id().unwrap().to_string();
    let kill = Command::new("kill").args([signal, &pid]).status().await;
    assert!(kill.unwrap().success());
}

#[tokio::test]
async fn stdout_has_only_the_token_and_the_lease_stays() {
    let d = start().await;
    let t = d.claim(&["--holder", "alice"]).await;
    let (child, mut stderr) = d.waiter().await;
    d.release(&t).await;
    let o = tokio::time::timeout(DEADLINE, child.wait_with_output()).await;
    let o = o.unwrap().unwrap();
    assert!(o.status.success());
    let t = String::from_utf8(o.stdout).unwrap();
    let t = t.strip_suffix('\n').unwrap();
    assert!(t.len() == 32 && t.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(stderr.next_line().await.unwrap(), None);

    // The process has ended; its lease has not.
    let o = d.stw(&["reset", B, "--token", t]).await;
    assert!(o.status.success(), "{o:?}");
    d.release(t).await;

    // A free board is claimed at once, and nothing else is printed.
    let o = d.stw(&["claim", B, "--wait"]).await;
    assert!(o.status.success() && o.stderr.is_empty(), "{o:?}");
    let t = String::from_utf8(o.stdout).unwrap();
    d.release(t.trim_end()).await;
}

#[tokio::test]
async fn time_limit_exits_3() {
    let d = start().await;
    d.claim(&["--holder", "alice"]).await;
    let o = d.stw(&["claim", B, "--wait", "1s"]).await;
    assert_eq!(o.status.code(), Some(3));
    assert!(o.stdout.is_empty());
    let stderr = String::from_utf8(o.stderr).unwrap();
    let last = stderr.lines().last().unwrap();
    assert!(last.starts_with("stw: busy, held by alice ("), "{stderr}");
    assert!(!last.contains("waiting"), "{stderr}");
}

#[tokio::test]
async fn ended_by_a_signal_leaves_the_line() {
    let d = start().await;
    let t = d.claim(&["--holder", "alice"]).await;
    let (mut child, _stderr) = d.waiter().await;
    // Not SIGINT: a test run in the background (`cargo test &`) has it ignored.
    signal(&child, "-TERM").await;
    assert!(!child.wait().await.unwrap().success());
    tokio::time::sleep(Duration::from_millis(200)).await;
    d.release(&t).await;
    d.claim(&["--holder", "bob"]).await;
}

#[tokio::test]
async fn killed_at_the_grant_frees_the_board() {
    let d = start().await;
    let t = d.claim(&["--holder", "alice"]).await;
    let (mut child, _stderr) = d.waiter().await;
    // Stopped, it cannot take the lease it is granted.
    signal(&child, "-STOP").await;
    d.release(&t).await;
    d.until("held by waiter").await;
    child.kill().await.unwrap();
    // Its lease would last 10 minutes.
    d.until("attached  -").await;
    d.claim(&["--holder", "bob"]).await;
}

/// `stw mcp` as a process, initialized.
struct Mcp {
    child: Child,
    stdin: ChildStdin,
    stdout: Lines<BufReader<ChildStdout>>,
}

impl Mcp {
    async fn start(d: &Daemon) -> Self {
        let mut c = d.command(&["mcp", "--holder", "agent"]);
        let mut child = c
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut m = Mcp {
            stdin: child.stdin.take().unwrap(),
            stdout: BufReader::new(child.stdout.take().unwrap()).lines(),
            child,
        };
        let init = json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": {"name": "test", "version": "1"},
        });
        m.send(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": init}))
            .await;
        m.answer().await;
        m.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await;
        m
    }

    async fn send(&mut self, msg: Value) {
        let line = format!("{msg}\n");
        self.stdin.write_all(line.as_bytes()).await.unwrap();
    }

    async fn answer(&mut self) -> Value {
        let line = tokio::time::timeout(DEADLINE, self.stdout.next_line()).await;
        serde_json::from_str(&line.unwrap().unwrap().unwrap()).unwrap()
    }

    /// Calls a tool that succeeds; returns its JSON result.
    async fn call(&mut self, tool: &str, args: Value) -> Value {
        let params = json!({"name": tool, "arguments": args});
        self.send(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": params}))
            .await;
        let r = self.answer().await["result"].take();
        assert_ne!(r["isError"], true, "{r}");
        serde_json::from_str(r["content"][0]["text"].as_str().unwrap()).unwrap()
    }
}

/// Run `command` in a shell that has neither `stw` nor the socket in its environment.
async fn sh(command: String) -> Output {
    let mut c = Command::new("sh");
    c.args(["-c", &command]).env_remove("STELLWERK_SOCKET");
    c.env("XDG_CONFIG_HOME", "/nonexistent");
    c.current_dir("/").kill_on_drop(true);
    let o = tokio::time::timeout(DEADLINE, c.output()).await;
    o.expect("still waiting").unwrap()
}

#[tokio::test]
async fn stw_wait_ends_when_it_is_the_agents_turn() {
    let d = start().await;
    let t = d.claim(&["--holder", "alice"]).await;
    let mut m = Mcp::start(&d).await;
    let claim = json!({"board": B, "purpose": "test fix", "wait": true});
    let r = m.call("claim_board", claim.clone()).await;
    let command = r["waiting"]["run_in_background"].as_str().unwrap();

    // Twice, as it may be started again; `&&` runs what follows only on the turn.
    let runs = [(); 2].map(|()| tokio::spawn(sh(format!("{command} && echo chained"))));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(runs.iter().all(|r| !r.is_finished()));
    d.release(&t).await;
    d.until("held by agent").await;
    let late = sh(command.to_owned()).await;
    assert!(late.status.success(), "{late:?}");
    for r in runs {
        let o = r.await.unwrap();
        assert!(o.status.success() && o.stderr.is_empty(), "{o:?}");
        let out = String::from_utf8(o.stdout).unwrap();
        assert!(
            out.starts_with(&format!("{B} is held for you for ")),
            "{out}"
        );
        assert!(out.ends_with("\nchained\n"), "{out}");
    }
    // It only reports: the lease still runs out unless the agent takes it.
    assert_eq!(m.call("claim_board", claim).await["board"], B);

    // The place is gone, so what follows does not run.
    m.call("release_board", json!({"board": B})).await;
    d.until("attached  -").await;
    let o = sh(format!("{command} && echo chained")).await;
    assert_eq!(o.status.code(), Some(1));
    assert!(o.stdout.is_empty());
    let want = "stw: no such wait: the place in line is gone, or the id is wrong\n";
    assert_eq!(String::from_utf8(o.stderr).unwrap(), want);
}

#[tokio::test]
async fn mcp_session_that_ends_right_after_a_claim_reports_nothing() {
    let d = start().await;
    // More than once, as the first renew may win the race.
    for _ in 0..10 {
        let mut m = Mcp::start(&d).await;
        let claim = json!({"board": B, "purpose": "test fix", "wait": true});
        assert_eq!(m.call("claim_board", claim).await["board"], B);
        drop(m.stdin);
        let o = m.child.wait_with_output().await.unwrap();
        assert_eq!(String::from_utf8(o.stderr).unwrap(), "");
        d.until("attached  -").await;
    }
}

#[tokio::test]
async fn flash_prints_the_note_or_the_refusal() {
    let d = start().await;
    let t = d.claim(&[]).await;
    let files = ["/fw/app.elf", "--bootloader", "/fw/boot.bin"];
    let target = ["--partitions", "/fw/table.csv", "--app-partition", "ota_0"];
    let args = [&["flash", B, "--token", &t][..], &files, &target].concat();
    let flash = async |code: i32, stderr: &str| {
        let o = d.stw(&args).await;
        assert_eq!(o.status.code(), Some(code), "{o:?}");
        assert!(o.stdout.is_empty(), "{o:?}");
        assert_eq!(String::from_utf8(o.stderr).unwrap(), stderr);
    };
    flash(0, "").await;
    let want = json!({"elf": "/fw/app.elf", "bootloader": "/fw/boot.bin",
                      "partition_table": "/fw/table.csv", "app_partition": "ota_0"});
    let flashed = d.fake.world().flashed.take();
    assert_eq!(serde_json::to_value(flashed).unwrap(), want);
    for note in ["otadata selected ota_1; cleared it", "warning: otadata"] {
        d.fake.world().flash_note = Some(note.into());
        flash(0, &format!("stw: {note}\n")).await;
    }
    d.fake.world().refuse_flash = Some("ota_1 would start".into());
    let refused = "stw: nothing written, board restarted: ota_1 would start\n";
    flash(1, refused).await;
}

#[tokio::test]
async fn flash_with_only_the_elf() {
    let d = start().await;
    let name = format!("stw-flash-{}", std::process::id());
    let dir = std::env::temp_dir().join(name);
    std::fs::create_dir_all(dir.join("target")).unwrap();
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    let (elf, file) = (dir.join("target/app.elf"), dir.join("stellwerk.toml"));
    let elf = elf.to_str().unwrap();
    std::fs::write(dir.join("boot.bin"), "").unwrap();
    std::fs::write(dir.join("table.csv"), "").unwrap();
    let toml = "bootloader = \"boot.bin\"\npartitions = \"table.csv\"\n";
    std::fs::write(&file, toml).unwrap();
    let mut want = json!({"elf": elf, "bootloader": dir.join("boot.bin"),
                          "partition_table": dir.join("table.csv")});
    let flashed = || serde_json::to_value(d.fake.world().flashed.take()).unwrap();

    let t = d.claim(&[]).await;
    let o = d.stw(&["flash", B, "--token", &t, elf]).await;
    assert!(o.status.success() && o.stdout.is_empty(), "{o:?}");
    let used = format!("stw: defaults from {}\n", file.display());
    assert_eq!(String::from_utf8(o.stderr).unwrap(), used);
    assert_eq!(flashed(), want);
    d.release(&t).await;

    let mut m = Mcp::start(&d).await;
    m.call("claim_board", json!({"board": B, "purpose": "test fix"}))
        .await;
    let r = m.call("flash", json!({"board": B, "elf": elf})).await;
    assert_eq!(r["defaults_from"], json!(file));
    assert_eq!(flashed(), want);
    // What is given wins.
    let args = json!({"board": B, "elf": elf, "bootloader": "/fw/boot.bin",
                      "app_partition": "ota_1"});
    m.call("flash", args).await;
    want["bootloader"] = "/fw/boot.bin".into();
    want["app_partition"] = "ota_1".into();
    assert_eq!(flashed(), want);
    std::fs::remove_file(&file).unwrap();
    let args = json!({"board": B, "elf": elf, "bootloader": "/fw/boot.bin",
                      "partition_table": "/fw/table.csv"});
    let r = m.call("flash", args).await;
    assert_eq!(r.get("defaults_from"), None);

    let o = d.stw(&["flash", B, "--token", &t, elf]).await;
    assert_eq!(o.status.code(), Some(1));
    let e = String::from_utf8(o.stderr).unwrap();
    assert!(e.starts_with("stw: no stellwerk.toml from "), "{e}");
    assert!(e.ends_with("; pass --bootloader and --partitions\n"), "{e}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn names_work_and_a_token_stays_with_its_board() {
    const OTHER: &str = "02:00:00:00:00:02";
    let d = start().await;
    let device = (OTHER.into(), 2, Behaviour::Ok);
    d.fake.world().devices.push(device);
    d.until(&format!("{OTHER}  esp32s3  attached")).await;
    let discover = async || {
        let o = d.stw(&["discover"]).await;
        assert!(o.status.success(), "{o:?}");
        [o.stdout, o.stderr].map(|b| String::from_utf8(b).unwrap())
    };
    let header = "SERIAL             CHIP     STATE     LEASE";
    let plain = format!("{header}\n{B}  esp32s3  attached  -\n{OTHER}  esp32s3  attached  -\n");
    assert_eq!(discover().await, [&plain, ""]);

    let file = d.config.join("stellwerk/config.toml");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let write = |text: &str| std::fs::write(&file, text).unwrap();
    let name = |serial| write(&format!("[boards]\nsensor-board = \"{serial}\"\n"));
    name(B);
    let named =
        plain
            .replacen("LEASE\n", "LEASE  NAME\n", 1)
            .replacen("-\n", "-      sensor-board\n", 1);
    assert_eq!(discover().await, [&named, ""]);

    let said = format!("stw: sensor-board is {B}\n");
    let o = d.stw(&["claim", "--wait", "sensor-board"]).await;
    assert_eq!(String::from_utf8(o.stderr).unwrap(), said);
    let t = String::from_utf8(o.stdout).unwrap();
    let t = t.trim_end();
    let with_token = async |command: &str, board: &str| {
        let o = d.stw(&[command, board, "--token", t]).await;
        (o.status.code(), String::from_utf8(o.stderr).unwrap())
    };
    for command in ["renew", "reset"] {
        assert_eq!(
            with_token(command, "sensor-board").await,
            (Some(0), said.clone())
        );
    }
    let flash = [
        "flash",
        "sensor-board",
        "--token",
        t,
        "/fw/app.elf",
        "--bootloader",
        "/fw/boot.bin",
        "--partitions",
        "/fw/table.csv",
    ];
    assert!(d.stw(&flash).await.status.success());
    assert!(d.fake.world().flashed.take().is_some());

    // The name moves: the token is for the first board, so nothing is flashed.
    name(OTHER);
    let o = d.stw(&flash).await;
    assert_eq!(o.status.code(), Some(1));
    let want = format!("stw: sensor-board is {OTHER}\nstw: no live lease for this token\n");
    assert_eq!(String::from_utf8(o.stderr).unwrap(), want);
    assert!(d.fake.world().flashed.is_none());

    // A place in line stays with the board that the name meant.
    name(B);
    let mut waiter = d
        .command(&["claim", "--wait", "sensor-board", "--holder", "waiter"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = BufReader::new(waiter.stderr.take().unwrap()).lines();
    for want in ["sensor-board is ", "place 1 in line"] {
        let line = stderr.next_line().await.unwrap().unwrap();
        assert!(line.contains(want), "{line}");
    }
    name(OTHER);
    d.release(t).await;
    assert!(waiter.wait().await.unwrap().success());
    d.until(&format!("{B}  esp32s3  attached  held by waiter"))
        .await;

    // A broken file stops the names, not `discover` or a serial number.
    write("broken");
    let [out, err] = discover().await;
    assert!(out.contains(OTHER) && !out.contains("sensor-board"));
    let start = format!("stw: {}: TOML parse error", file.display());
    assert!(err.starts_with(&start), "{err}");
    let o = d.stw(&["claim", "sensor-board"]).await;
    assert!(o.status.code() == Some(1) && o.stderr.starts_with(start.as_bytes()));
    let o = d.stw(&["claim", OTHER]).await;
    assert!(o.status.success() && o.stderr.is_empty(), "{o:?}");

    // A missing include is only a warning.
    write("[[include]]\npath = \"gone.toml\"\n");
    let gone = file.with_file_name("gone.toml");
    let want = format!(
        "stw: warning: {}, included in {}, does not exist\n",
        gone.display(),
        file.display()
    );
    assert_eq!(discover().await[1], want);
}
