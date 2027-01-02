//! The SSH tunnel: local `127.0.0.1:<tunnel_port>` to the pod's loopback Ollama.
//! The child `ssh` is killed when the `Tunnel` is dropped.

use std::io::{BufRead, BufReader};
use std::net::{SocketAddr, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::config::{LOCAL_OLLAMA_PORT, REMOTE_OLLAMA_PORT};
use crate::error::{Error, Result};
use crate::proc;

pub struct Tunnel {
    child: Child,
    pub alias: String,
    pub local_port: u16,
    stderr: Arc<Mutex<Vec<String>>>,
}

pub fn port_open(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok()
}

pub fn ssh_args(alias: &str, local_port: u16) -> Vec<String> {
    vec![
        "-N".into(),
        "-T".into(),
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "ExitOnForwardFailure=yes".into(),
        "-o".into(),
        "ServerAliveInterval=15".into(),
        "-o".into(),
        "ServerAliveCountMax=3".into(),
        "-o".into(),
        "ConnectTimeout=15".into(),
        "-L".into(),
        forward_spec(local_port),
        alias.into(),
    ]
}

/// The `-L` spec offrig passes; an `ssh` whose command line carries it is offrig's.
pub fn forward_spec(local_port: u16) -> String {
    format!("127.0.0.1:{local_port}:127.0.0.1:{REMOTE_OLLAMA_PORT}")
}

/// A process listening on a local port: what the orphan check looks at.
#[derive(Debug, Clone, PartialEq)]
pub struct Listener {
    pub pid: u32,
    pub name: String,
    pub command_line: String,
}

/// The machine's processes, as far as the orphan check needs them. The real one asks
/// the OS; tests pass a fake, so no test ever probes or kills a real process.
pub trait Processes {
    /// Who listens on 127.0.0.1:`port`, if anyone.
    fn listener(&self, port: u16) -> Result<Option<Listener>>;
    fn kill(&self, pid: u32) -> Result<()>;
}

/// The real processes.
pub struct System;

#[cfg(windows)]
impl Processes for System {
    fn listener(&self, port: u16) -> Result<Option<Listener>> {
        let script = format!(
            "$c = Get-NetTCPConnection -LocalAddress 127.0.0.1 -LocalPort {port} -State Listen -ErrorAction SilentlyContinue | Select-Object -First 1; \
             if (-not $c) {{ 'none'; exit }}; \
             $p = Get-CimInstance Win32_Process -Filter \"ProcessId=$($c.OwningProcess)\"; \
             \"$($p.ProcessId)`t$($p.Name)`t$($p.CommandLine)\""
        );
        let mut cmd = Command::new("powershell");
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
        let out = proc::run_with_timeout(
            &mut cmd,
            Duration::from_secs(30),
            "checking the tunnel port",
        )?;
        let mut f = out.stdout.trim().splitn(3, '\t');
        let (Some(pid), Some(name), cmdline) = (
            f.next().and_then(|v| v.trim().parse::<u32>().ok()),
            f.next(),
            f.next().unwrap_or(""),
        ) else {
            return Ok(None);
        };
        Ok(Some(Listener {
            pid,
            name: name.trim().to_string(),
            command_line: cmdline.trim().to_string(),
        }))
    }

    fn kill(&self, pid: u32) -> Result<()> {
        let mut cmd = Command::new("powershell");
        cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &format!("Stop-Process -Id {pid} -Force"),
        ]);
        proc::run_with_timeout(
            &mut cmd,
            Duration::from_secs(30),
            "stopping an orphan tunnel",
        )?;
        Ok(())
    }
}

#[cfg(not(windows))]
fn run_unix_cmd(program: &str, args: &[&str], timeout: Duration, what: &str) -> Result<String> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    Ok(proc::run_with_timeout(&mut cmd, timeout, what)?.stdout)
}

#[cfg(not(windows))]
impl Processes for System {
    fn listener(&self, port: u16) -> Result<Option<Listener>> {
        unix_listener_with(port, |prog, args, what| {
            run_unix_cmd(prog, args, Duration::from_secs(10), what)
        })
    }

    fn kill(&self, pid: u32) -> Result<()> {
        unix_kill_with(pid, |prog, args, what| {
            run_unix_cmd(prog, args, Duration::from_secs(15), what)
        })
    }
}

/// Platform-independent Unix listener lookup (`lsof`, falling back to `ss`, then `ps`).
#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn unix_listener_with<F>(port: u16, mut run: F) -> Result<Option<Listener>>
where
    F: FnMut(&str, &[&str], &str) -> Result<String>,
{
    let port_spec = format!("-iTCP:{port}");
    let pid = match run(
        "lsof",
        &["-nP", &port_spec, "-sTCP:LISTEN", "-Fp"],
        "checking who owns the tunnel port",
    ) {
        Ok(stdout) => parse_unix_lsof_pid(&stdout),
        Err(_) => {
            let ss_filter = format!("sport = :{port}");
            match run(
                "ss",
                &["-tlnp", &ss_filter],
                "checking who owns the tunnel port",
            ) {
                Ok(stdout) => parse_unix_ss_pid(&stdout),
                Err(_) => None,
            }
        }
    };
    let Some(pid) = pid else {
        return Ok(None);
    };
    let pid_str = pid.to_string();
    let comm_stdout = run(
        "ps",
        &["-p", &pid_str, "-o", "comm="],
        "reading tunnel process name",
    )?;
    let args_stdout = run(
        "ps",
        &["-p", &pid_str, "-o", "args="],
        "reading tunnel command line",
    )?;
    let name = normalize_unix_comm(&comm_stdout);
    let command_line = args_stdout.trim().to_string();
    if name.is_empty() && command_line.is_empty() {
        return Ok(None);
    }
    Ok(Some(Listener {
        pid,
        name,
        command_line,
    }))
}

/// Platform-independent Unix `kill -TERM <pid>` dispatcher.
#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn unix_kill_with<F>(pid: u32, mut run: F) -> Result<()>
where
    F: FnMut(&str, &[&str], &str) -> Result<String>,
{
    let pid_str = pid.to_string();
    let _ = run("kill", &["-TERM", &pid_str], "stopping an orphan tunnel")?;
    Ok(())
}

/// Extract the first listener PID from `lsof -Fp` output (`p<pid>` lines).
#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn parse_unix_lsof_pid(stdout: &str) -> Option<u32> {
    stdout
        .lines()
        .filter_map(|line| line.trim().strip_prefix('p'))
        .filter_map(|raw| raw.parse::<u32>().ok())
        .find(|&pid| pid > 0)
}

/// Extract the first listener PID from `ss -tlnp` output (`users:(("ssh",pid=1234,fd=5))`).
#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn parse_unix_ss_pid(stdout: &str) -> Option<u32> {
    for part in stdout.split("pid=").skip(1) {
        let digits: String = part.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(pid) = digits.parse::<u32>()
            && pid > 0
        {
            return Some(pid);
        }
    }
    None
}

/// Normalize `ps -o comm=` output (which may include a path like `/usr/bin/ssh`) to its basename.
#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn normalize_unix_comm(raw: &str) -> String {
    let trimmed = raw.trim();
    std::path::Path::new(trimmed)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(trimmed)
        .to_string()
}

/// Whether `l` is the tunnel of exactly this lane: an `ssh` whose command line carries
/// this lane's forward (`-L 127.0.0.1:<port>:...`) and ends with this lane's alias.
/// Another lane's tunnel differs in one or both, and so is never this lane's to kill.
pub fn is_lane_tunnel(l: &Listener, alias: &str, local_port: u16) -> bool {
    let unquote = |t: &str| t.trim_matches(['"', '\'']).to_string();
    let name = l.name.to_ascii_lowercase();
    if name != "ssh" && name != "ssh.exe" {
        return false;
    }
    let tokens: Vec<String> = l.command_line.split_whitespace().map(unquote).collect();
    let spec = forward_spec(local_port);
    tokens.contains(&spec) && tokens.last().is_some_and(|t| t == alias)
}

/// A tunnel left behind by a crashed run still holds the port. Kill it, but only if
/// the listener is an `ssh` carrying this lane's exact forward spec and alias.
/// Returns whether one was reclaimed.
pub fn reclaim_orphan_with(procs: &dyn Processes, alias: &str, local_port: u16) -> Result<bool> {
    match procs.listener(local_port)? {
        Some(l) if is_lane_tunnel(&l, alias, local_port) => {
            procs.kill(l.pid)?;
            std::thread::sleep(Duration::from_millis(500));
            Ok(true)
        }
        _ => Ok(false),
    }
}

pub fn reclaim_orphan(alias: &str, local_port: u16) -> Result<bool> {
    reclaim_orphan_with(&System, alias, local_port)
}

impl Tunnel {
    /// Start the tunnel and wait until its local port accepts connections.
    pub fn start(alias: &str, local_port: u16, timeout: Duration) -> Result<Self> {
        Self::start_with(&System, alias, local_port, timeout)
    }

    /// [`Tunnel::start`] with the process view injected.
    pub fn start_with(
        procs: &dyn Processes,
        alias: &str,
        local_port: u16,
        timeout: Duration,
    ) -> Result<Self> {
        if local_port == LOCAL_OLLAMA_PORT {
            return Err(Error::Guard(format!(
                "refusing to tunnel on {local_port}: that is the local Ollama port"
            )));
        }
        if port_open(local_port) {
            reclaim_orphan_with(procs, alias, local_port)?;
        }
        if port_open(local_port) {
            return Err(Error::Guard(format!(
                "127.0.0.1:{local_port} is already in use by another process; offrig will not share it"
            )));
        }
        let mut cmd = Command::new("ssh");
        cmd.args(ssh_args(alias, local_port))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = proc::quiet(&mut cmd)
            .spawn()
            .map_err(|e| Error::io("starting the ssh tunnel", e))?;
        let stderr = Arc::new(Mutex::new(Vec::new()));
        if let Some(pipe) = child.stderr.take() {
            let sink = Arc::clone(&stderr);
            std::thread::spawn(move || {
                for line in BufReader::new(pipe)
                    .lines()
                    .map_while(std::result::Result::ok)
                {
                    // A poisoned log only loses diagnostics; keep collecting.
                    let mut v = sink
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    v.push(line);
                    if v.len() > 200 {
                        v.remove(0);
                    }
                }
            });
        }
        let mut t = Tunnel {
            child,
            alias: alias.to_string(),
            local_port,
            stderr,
        };
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(Some(status)) = t.child.try_wait() {
                return Err(Error::Ssh(format!(
                    "tunnel exited ({status}): {}",
                    t.last_error()
                )));
            }
            if port_open(local_port) {
                return Ok(t);
            }
            if Instant::now() >= deadline {
                let msg = t.last_error();
                t.stop();
                return Err(Error::Timeout(format!("tunnel to {alias} ({msg})")));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    pub fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub fn last_error(&self) -> String {
        let v = self
            .stderr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        v.iter()
            .rev()
            .find(|l| !l.trim().is_empty())
            .cloned()
            .unwrap_or_default()
    }

    pub fn stop(&mut self) {
        proc::kill(&mut self.child);
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forwards_loopback_to_loopback_and_fails_hard() {
        let a = ssh_args("offrig", 11435);
        assert!(a.contains(&"127.0.0.1:11435:127.0.0.1:11434".to_string()));
        assert!(a.contains(&"ExitOnForwardFailure=yes".to_string()));
        assert_eq!(a.last().map(String::as_str), Some("offrig"));
    }

    #[test]
    fn refuses_local_ollama_port() {
        let err = Tunnel::start("offrig", 11434, Duration::from_secs(1))
            .err()
            .expect("must refuse");
        assert!(matches!(err, Error::Guard(_)));
    }

    /// Processes that exist only in the test: one listener, and a record of kills.
    struct Fake {
        listener: Option<Listener>,
        killed: std::sync::Mutex<Vec<u32>>,
    }

    impl Fake {
        fn holding(command_line: &str) -> Self {
            Fake::with(Some(Listener {
                pid: 4242,
                name: "ssh.exe".into(),
                command_line: command_line.into(),
            }))
        }

        fn with(listener: Option<Listener>) -> Self {
            Fake {
                listener,
                killed: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn kills(&self) -> Vec<u32> {
            self.killed.lock().expect("kills").clone()
        }
    }

    impl Processes for Fake {
        fn listener(&self, _port: u16) -> Result<Option<Listener>> {
            Ok(self.listener.clone())
        }

        fn kill(&self, pid: u32) -> Result<()> {
            self.killed.lock().expect("kills").push(pid);
            Ok(())
        }
    }

    fn ssh_line(alias: &str, port: u16) -> String {
        format!(
            "\"C:\\Windows\\System32\\OpenSSH\\ssh.exe\" {}",
            ssh_args(alias, port).join(" ")
        )
    }

    #[test]
    fn refuses_a_port_someone_else_holds() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = l.local_addr().expect("addr").port();
        // A fake process view: the real one is never asked about a real process.
        let other = Fake::with(Some(Listener {
            pid: 7,
            name: "something.exe".into(),
            command_line: "something.exe --serve".into(),
        }));
        let err = Tunnel::start_with(&other, "offrig", port, Duration::from_secs(1))
            .err()
            .expect("must refuse");
        assert!(err.to_string().contains("already in use"));
        assert!(
            other.kills().is_empty(),
            "someone else's process is never killed"
        );
    }

    #[test]
    fn a_tunnel_of_another_lane_is_never_reclaimed() {
        // Same port, different alias: another project's tunnel on a port this lane
        // was (wrongly) pointed at.
        let theirs = Fake::holding(&ssh_line("offrig-aspire-si", 11500));
        assert!(!reclaim_orphan_with(&theirs, "offrig-ai-jam-sessions", 11500).expect("reclaim"));
        // Same alias, different port.
        assert!(!reclaim_orphan_with(&theirs, "offrig-aspire-si", 11502).expect("reclaim"));
        // The plain lane's tunnel is not a project lane's, and the reverse.
        let plain = Fake::holding(&ssh_line("offrig", 11435));
        assert!(!reclaim_orphan_with(&plain, "offrig-aspire-si", 11435).expect("reclaim"));
        assert!(!reclaim_orphan_with(&theirs, "offrig", 11500).expect("reclaim"));
        // An alias that merely ends the same way is another alias.
        let longer = Fake::holding(&ssh_line("x-offrig", 11435));
        assert!(!reclaim_orphan_with(&longer, "offrig", 11435).expect("reclaim"));
        assert!(theirs.kills().is_empty() && plain.kills().is_empty() && longer.kills().is_empty());
    }

    #[test]
    fn this_lanes_own_orphan_is_reclaimed() {
        let mine = Fake::holding(&ssh_line("offrig-aspire-si", 11500));
        assert!(reclaim_orphan_with(&mine, "offrig-aspire-si", 11500).expect("reclaim"));
        assert_eq!(mine.kills(), [4242]);
        let plain = Fake::holding(&ssh_line("offrig", 11435));
        assert!(reclaim_orphan_with(&plain, "offrig", 11435).expect("reclaim"));
        assert_eq!(plain.kills(), [4242]);
    }

    #[test]
    fn only_ssh_processes_are_ever_reclaimed() {
        let imposter = Fake::with(Some(Listener {
            pid: 9,
            name: "notssh.exe".into(),
            command_line: ssh_line("offrig", 11435),
        }));
        assert!(!reclaim_orphan_with(&imposter, "offrig", 11435).expect("reclaim"));
        assert!(imposter.kills().is_empty());
        assert!(!reclaim_orphan_with(&Fake::with(None), "offrig", 11435).expect("reclaim"));
    }

    #[test]
    fn unix_listener_parsers_extract_pid_and_normalize_comm() {
        assert_eq!(
            parse_unix_lsof_pid("p4242\nf7\nn127.0.0.1:11435\n"),
            Some(4242)
        );
        assert_eq!(parse_unix_lsof_pid("p0\n"), None);
        assert_eq!(parse_unix_lsof_pid(""), None);

        let ss_out = r#"State  Recv-Q Send-Q Local Address:Port Peer Address:Port Process
LISTEN 0      128    127.0.0.1:11435    0.0.0.0:*         users:(("ssh",pid=9182,fd=5))"#;
        assert_eq!(parse_unix_ss_pid(ss_out), Some(9182));
        assert_eq!(
            parse_unix_ss_pid("LISTEN 0 128 127.0.0.1:11435 0.0.0.0:*"),
            None
        );

        assert_eq!(normalize_unix_comm("/usr/bin/ssh\n"), "ssh");
        assert_eq!(normalize_unix_comm("ssh"), "ssh");
        let unix_listener = Listener {
            pid: 9182,
            name: normalize_unix_comm("/usr/bin/ssh"),
            command_line: "ssh -N -L 127.0.0.1:11435:127.0.0.1:11434 offrig".into(),
        };
        assert!(is_lane_tunnel(&unix_listener, "offrig", 11435));
    }

    #[test]
    fn unix_listener_with_handles_lsof_ss_fallback_empty_and_kill() {
        // 1. lsof succeeds -> ps comm & args -> Listener
        let found = unix_listener_with(11435, |prog, args, _| match (prog, args.last().copied()) {
            ("lsof", _) => Ok("p4242\n".into()),
            ("ps", Some("comm=")) => Ok("/usr/bin/ssh\n".into()),
            ("ps", Some("args=")) => {
                Ok("ssh -N -L 127.0.0.1:11435:127.0.0.1:11434 offrig\n".into())
            }
            _ => Err(Error::Guard("unexpected".into())),
        })
        .expect("lsof path");
        assert_eq!(
            found,
            Some(Listener {
                pid: 4242,
                name: "ssh".into(),
                command_line: "ssh -N -L 127.0.0.1:11435:127.0.0.1:11434 offrig".into(),
            })
        );

        // 2. lsof fails -> ss fallback succeeds -> Listener
        let via_ss =
            unix_listener_with(11435, |prog, args, _| match (prog, args.last().copied()) {
                ("lsof", _) => Err(Error::Guard("lsof missing".into())),
                ("ss", _) => Ok(
                    r#"LISTEN 0 128 127.0.0.1:11435 0.0.0.0:* users:(("ssh",pid=9182,fd=5))"#
                        .into(),
                ),
                ("ps", Some("comm=")) => Ok("ssh\n".into()),
                ("ps", Some("args=")) => {
                    Ok("ssh -N -L 127.0.0.1:11435:127.0.0.1:11434 offrig".into())
                }
                _ => Err(Error::Guard("unexpected".into())),
            })
            .expect("ss fallback");
        assert_eq!(via_ss.as_ref().map(|l| l.pid), Some(9182));

        // 3. both lsof and ss fail -> Ok(None)
        let none_both =
            unix_listener_with(11435, |_, _, _| Err(Error::Guard("unavailable".into())))
                .expect("both missing");
        assert!(none_both.is_none());

        // 4. lsof returns no pid -> Ok(None)
        let none_empty = unix_listener_with(11435, |_, _, _| Ok(String::new())).expect("empty");
        assert!(none_empty.is_none());

        // 5. ps returns empty name and command line -> Ok(None)
        let exited = unix_listener_with(11435, |prog, _, _| match prog {
            "lsof" => Ok("p4242\n".into()),
            "ps" => Ok("   \n".into()),
            _ => Err(Error::Guard("unexpected".into())),
        })
        .expect("exited between lsof and ps");
        assert!(exited.is_none());

        // 6. unix_kill_with dispatches kill -TERM <pid>
        let mut seen = Vec::new();
        unix_kill_with(4242, |prog, args, _| {
            seen.push((
                prog.to_string(),
                args.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            ));
            Ok(String::new())
        })
        .expect("kill");
        assert_eq!(
            seen,
            vec![(
                "kill".to_string(),
                vec!["-TERM".to_string(), "4242".to_string()]
            )]
        );
    }
}
