//! Stdio transport layer: spawns either `ssh -T user@host <pane-host>` or a
//! local `pane-host` (`--demo`), and exchanges framed `ClientMsg` / `HostMsg`
//! packets on background threads.
//!
//! When connecting over SSH with the default `--host-bin` (`"pane-host"`), the
//! static `x86_64-unknown-linux-musl` `pane-host` binary embedded in this
//! executable is automatically deployed to `~/.cache/pane/pane-host-<version>`
//! on the remote machine if not already present.
//!
//! Zero-config onboarding: a local ed25519 key is generated on demand, new host
//! keys are accepted (`StrictHostKeyChecking=accept-new`), and connection
//! failures are classified so the UI can offer a one-click host-key reset or an
//! inline password prompt that installs the local public key.

use std::fs;
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;

use anyhow::{Context, Result, bail};
use crossbeam_channel::{Receiver, Sender, unbounded};
use pane_proto::{ClientMsg, FrameError, HostMsg, read_frame, write_frame};

/// Default CLI `--host-bin` value that triggers zero-config SSH auto-deploy.
const DEFAULT_HOST_BIN: &str = "pane-host";

/// Static `x86_64-unknown-linux-musl` build of `pane-host` embedded for
/// zero-config deployment onto any x86_64 Linux host.
const EMBEDDED_HOST_BIN: &[u8] =
    include_bytes!("../../../target/x86_64-unknown-linux-musl/release/pane-host");

/// Compute a fast deterministic 64-bit FNV-1a fingerprint of the embedded binary
/// so any rebuild of `pane-host` automatically invalidates stale remote caches.
fn embedded_bin_hash() -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in EMBEDDED_HOST_BIN {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Content-addressed cached remote path (`$HOME/.cache/pane/pane-host-<ver>-<hash>`).
fn remote_deploy_path() -> String {
    format!("$HOME/.cache/pane/pane-host-{}-{:016x}", env!("CARGO_PKG_VERSION"), embedded_bin_hash())
}

/// Atomic remote install command: skips upload only if this exact binary
/// fingerprint exists AND matches `expected_len` bytes numerically; otherwise
/// writes to PID-scoped `.tmp.$$` (optionally piping through `gzip -dc`),
/// verifies exact decompressed byte length before marking executable and
/// swapping in atomically, and prunes older cached `pane-host-*` binaries.
fn remote_bootstrap_cmd(deploy_path: &str, expected_len: usize, compressed: bool) -> String {
    let pipe = if compressed { "gzip -dc" } else { "cat" };
    format!(
        "mkdir -p \"$HOME/.cache/pane\" && \
         for p in /proc/[0-9]*; do e=$(readlink \"$p/exe\" 2>/dev/null) || continue; \
         case \"$e\" in \"$HOME\"/.cache/pane/pane-host-*) kill \"${{p#/proc/}}\" 2>/dev/null || true;; esac; done; \
         tmp=\"{deploy_path}.tmp.$$\"; \
         cur_sz=$(wc -c < \"{deploy_path}\" 2>/dev/null | tr -d '[:space:]'); cur_sz=${{cur_sz:-0}}; \
         if [ ! -x \"{deploy_path}\" ] || [ \"$cur_sz\" -ne \"{expected_len}\" ]; then \
         {pipe} > \"$tmp\" && \
         new_sz=$(wc -c < \"$tmp\" 2>/dev/null | tr -d '[:space:]'); new_sz=${{new_sz:-0}}; \
         if [ \"$new_sz\" -ne \"{expected_len}\" ]; then \
           rm -f \"$tmp\"; \
           echo \"pane-host upload truncated: got $new_sz bytes, expected {expected_len}\" >&2; \
           exit 1; \
         fi; \
         chmod +x \"$tmp\" && \
         mv \"$tmp\" \"{deploy_path}\" && \
         find \"$HOME/.cache/pane\" -maxdepth 1 -type f -name 'pane-host-*' ! -path \"{deploy_path}\" -delete 2>/dev/null || true; \
         fi"
    )
}

/// Compress `data` using local `gzip -6` CLI (pure fallback to `None` if unavailable).
fn gzip_compress(data: &[u8]) -> Option<Vec<u8>> {
    let mut child = Command::new("gzip")
        .args(["-6", "-c"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdin = child.stdin.take()?;
    let data_owned = data.to_vec();
    let writer = thread::spawn(move || {
        let _ = stdin.write_all(&data_owned);
    });
    let out = child.wait_with_output().ok()?;
    let _ = writer.join();
    if out.status.success() && out.stdout.len() < data.len() {
        Some(out.stdout)
    } else {
        None
    }
}

/// How the client connects to `pane-host`.
#[derive(Debug, Clone)]
pub enum LaunchMode {
    Ssh { target: String, host_bin: String, ssh_opts: Vec<String> },
    Demo { host_bin_override: Option<String> },
}

impl LaunchMode {
    pub fn label(&self) -> String {
        match self {
            Self::Ssh { target, .. } => target.clone(),
            Self::Demo { .. } => "local demo".into(),
        }
    }

    pub fn is_demo(&self) -> bool {
        matches!(self, Self::Demo { .. })
    }
}

/// A classified SSH connection failure that the UI can act on.
#[derive(Debug, Clone)]
pub enum ConnectError {
    /// Remote host key changed (possible MITM). Needs `ssh-keygen -R <host>`.
    HostKeyChanged { target: String, detail: String },
    /// Public-key auth failed; a password is required to install the key.
    PermissionDenied { target: String, detail: String },
    /// Tailscale SSH requires browser re-authentication at `url`.
    TailscaleAuth { target: String, url: String },
    /// Any other failure (network, DNS, bootstrap, etc.).
    Other(String),
}

impl ConnectError {
    /// The SSH target this error refers to, if any.
    pub fn target(&self) -> Option<&str> {
        match self {
            Self::HostKeyChanged { target, .. }
            | Self::PermissionDenied { target, .. }
            | Self::TailscaleAuth { target, .. } => Some(target),
            Self::Other(_) => None,
        }
    }

    /// A short human-readable summary for the overlay title/body.
    pub fn message(&self) -> String {
        match self {
            Self::HostKeyChanged { target, detail } => {
                format!("Host key for {target} has changed.\n{detail}")
            }
            Self::PermissionDenied { target, .. } => {
                format!("SSH authentication to {target} failed (no key installed yet).")
            }
            Self::TailscaleAuth { target, url } => {
                format!("Tailscale SSH for {target} needs browser authentication.\nOpen: {url}")
            }
            Self::Other(m) => m.clone(),
        }
    }
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for ConnectError {}

/// Events emitted by the background transport threads toward the UI.
pub enum TransportEvent {
    Msg { msg: HostMsg, wire_bytes: usize },
    Sent { wire_bytes: usize },
    Stderr(String),
    Disconnected(String),
}

pub struct Transport {
    tx: Sender<ClientMsg>,
    pub rx: Receiver<TransportEvent>,
    child: Option<Child>,
}

impl Transport {
    pub fn connect(mode: &LaunchMode, ctx: egui::Context) -> Result<Self, ConnectError> {
        Self::connect_with_progress(mode, ctx, |_| {})
    }

    pub fn connect_with_progress(
        mode: &LaunchMode,
        ctx: egui::Context,
        on_progress: impl Fn(String),
    ) -> Result<Self, ConnectError> {
        on_progress("Connecting via SSH…".into());
        // Zero-config SSH bootstrap when `--host-bin` is left at its default.
        let effective_remote_bin = match mode {
            LaunchMode::Ssh { target, host_bin, ssh_opts } if host_bin == DEFAULT_HOST_BIN => {
                let deploy_path = remote_deploy_path();
                bootstrap_remote_host_with_progress(target, ssh_opts, &deploy_path, &on_progress)?;
                Some(deploy_path)
            }
            _ => None,
        };
        on_progress("Waiting for first frame…".into());

        let mut cmd = build_command(mode, effective_remote_bin.as_deref());
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());

        let mut child = cmd.spawn().map_err(|e| match mode {
            LaunchMode::Ssh { target, .. } => {
                ConnectError::Other(format!("failed to spawn ssh to {target}: {e}"))
            }
            LaunchMode::Demo { .. } => ConnectError::Other(format!(
                "failed to spawn local pane-host (build it with `cargo build --workspace`): {e}"
            )),
        })?;

        let stdin = child.stdin.take().ok_or_else(|| ConnectError::Other("child stdin missing".into()))?;
        let stdout = child.stdout.take().ok_or_else(|| ConnectError::Other("child stdout missing".into()))?;
        let stderr = child.stderr.take().ok_or_else(|| ConnectError::Other("child stderr missing".into()))?;

        let (cmd_tx, cmd_rx) = unbounded::<ClientMsg>();
        let (ev_tx, ev_rx) = unbounded::<TransportEvent>();

        // Writer thread: encodes ClientMsg frames to child stdin.
        let ev_tx_w = ev_tx.clone();
        let ctx_w = ctx.clone();
        thread::Builder::new()
            .name("pane-tx".into())
            .spawn(move || {
                let mut w = BufWriter::with_capacity(64 * 1024, stdin);
                while let Ok(msg) = cmd_rx.recv() {
                    match write_frame(&mut w, &msg).and_then(|n| w.flush().map(|()| n).map_err(FrameError::Io)) {
                        Ok(wire_bytes) => {
                            let _ = ev_tx_w.send(TransportEvent::Sent { wire_bytes });
                            ctx_w.request_repaint();
                        }
                        Err(e) => {
                            let _ = ev_tx_w.send(TransportEvent::Disconnected(format!("write failed: {e}")));
                            ctx_w.request_repaint();
                            break;
                        }
                    }
                }
            })
            .map_err(|e| ConnectError::Other(format!("spawn writer thread: {e}")))?;

        // Reader thread: decodes HostMsg frames from child stdout.
        let ev_tx_r = ev_tx.clone();
        let ctx_r = ctx.clone();
        thread::Builder::new()
            .name("pane-rx".into())
            .spawn(move || {
                let mut r = BufReader::with_capacity(128 * 1024, stdout);
                loop {
                    match read_frame::<_, HostMsg>(&mut r) {
                        Ok(Some((msg, wire_bytes))) => {
                            if ev_tx_r.send(TransportEvent::Msg { msg, wire_bytes }).is_err() {
                                break;
                            }
                            ctx_r.request_repaint();
                        }
                        Ok(None) => {
                            let _ = ev_tx_r.send(TransportEvent::Disconnected("remote host closed stream".into()));
                            ctx_r.request_repaint();
                            break;
                        }
                        Err(e) => {
                            let _ = ev_tx_r.send(TransportEvent::Disconnected(format!("stream error: {e}")));
                            ctx_r.request_repaint();
                            break;
                        }
                    }
                }
            })
            .map_err(|e| ConnectError::Other(format!("spawn reader thread: {e}")))?;

        // Stderr thread: forwards host diagnostics to local stderr + UI log.
        thread::Builder::new()
            .name("pane-stderr".into())
            .spawn(move || {
                let r = BufReader::new(stderr);
                for line in r.lines().map_while(Result::ok) {
                    eprintln!("[remote] {line}");
                    if ev_tx.send(TransportEvent::Stderr(line)).is_err() {
                        break;
                    }
                    ctx.request_repaint();
                }
            })
            .map_err(|e| ConnectError::Other(format!("spawn stderr thread: {e}")))?;

        Ok(Self { tx: cmd_tx, rx: ev_rx, child: Some(child) })
    }

    pub fn send(&self, msg: ClientMsg) {
        let _ = self.tx.send(msg);
    }
}

impl Drop for Transport {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn ssh_base_command(target: &str, ssh_opts: &[String]) -> Command {
    let mut cmd = Command::new("ssh");
    cmd.arg("-T"); // Disable remote PTY so stdio stays pure binary.
    cmd.args([
        "-o", "ServerAliveInterval=15",
        "-o", "ServerAliveCountMax=3",
        "-o", "ConnectTimeout=10",
        // Accept brand-new host keys automatically (no first-connect prompt);
        // changed keys still fail and are surfaced as `HostKeyChanged`.
        "-o", "StrictHostKeyChecking=accept-new",
        // Never block on an interactive password prompt — auth failures are
        // classified and handled by the UI (or the preflight terminal prompt).
        "-o", "BatchMode=yes",
        "-o", "Compression=no",
    ]);
    for opt in ssh_opts {
        cmd.args(["-o", opt]);
    }
    cmd.arg(target);
    cmd
}

/// Ensure the embedded static `pane-host` binary is installed at `deploy_path`
/// on `target`, classifying SSH failures for the UI.
fn bootstrap_remote_host(
    target: &str,
    ssh_opts: &[String],
    deploy_path: &str,
) -> Result<(), ConnectError> {
    bootstrap_remote_host_with_progress(target, ssh_opts, deploy_path, &|_| {})
}

fn bootstrap_remote_host_with_progress(
    target: &str,
    ssh_opts: &[String],
    deploy_path: &str,
    on_progress: &dyn Fn(String),
) -> Result<(), ConnectError> {
    // Prefer gzip-6 streaming (cuts ~3.4 MiB -> ~1.5 MiB on slow links); fall back
    // to raw only if local gzip is unavailable or the remote lacks `gzip`.
    if let Some(gz) = gzip_compress(EMBEDDED_HOST_BIN) {
        match run_bootstrap_upload(target, ssh_opts, deploy_path, &gz, true, on_progress) {
            Ok(()) => return Ok(()),
            Err(ConnectError::Other(msg))
                if msg.to_ascii_lowercase().contains("gzip")
                    && msg.to_ascii_lowercase().contains("not found") => {}
            Err(e) => return Err(e),
        }
    }
    run_bootstrap_upload(target, ssh_opts, deploy_path, EMBEDDED_HOST_BIN, false, on_progress)
}

fn run_bootstrap_upload(
    target: &str,
    ssh_opts: &[String],
    deploy_path: &str,
    payload: &[u8],
    compressed: bool,
    on_progress: &dyn Fn(String),
) -> Result<(), ConnectError> {
    let mut cmd = ssh_base_command(target, ssh_opts);
    cmd.arg(remote_bootstrap_cmd(deploy_path, EMBEDDED_HOST_BIN.len(), compressed))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| ConnectError::Other(format!("failed to spawn ssh while bootstrapping pane-host on {target}: {e}")))?;

    if let Some(mut stdin) = child.stdin.take() {
        let total = payload.len();
        let total_mb = total as f64 / (1024.0 * 1024.0);
        let mut sent = 0usize;
        // Stream in 64 KiB chunks so the waiting card shows live upload progress.
        for chunk in payload.chunks(64 * 1024) {
            match stdin.write_all(chunk) {
                Ok(()) => {
                    sent += chunk.len();
                    on_progress(format!(
                        "Uploading pane-host… {:.2} / {:.2} MB",
                        sent as f64 / (1024.0 * 1024.0),
                        total_mb
                    ));
                }
                // If the remote already has the cached binary, the remote shell exits
                // without running `gzip -dc`/`cat`, surfacing BrokenPipe cleanly.
                Err(e) if e.kind() == io::ErrorKind::BrokenPipe => break,
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(ConnectError::Other(format!(
                        "failed to stream pane-host binary to {target}: {e}"
                    )));
                }
            }
        }
        // Explicitly close stdin so remote decompressor sees EOF.
        drop(stdin);
    }

    let output = child
        .wait_with_output()
        .map_err(|e| ConnectError::Other(format!("failed while waiting for remote bootstrap on {target}: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(classify_ssh_failure(target, &stderr));
    }

    Ok(())
}

/// Classify an SSH failure from its stderr into an actionable [`ConnectError`].
fn classify_ssh_failure(target: &str, stderr: &str) -> ConnectError {
    let lower = stderr.to_ascii_lowercase();
    let detail = stderr.trim().to_string();

    // Tailscale SSH prints a browser check URL; surface it directly.
    if let Some(url) = extract_tailscale_url(stderr) {
        return ConnectError::TailscaleAuth { target: target.to_string(), url };
    }

    if stderr.contains("REMOTE HOST IDENTIFICATION HAS CHANGED")
        || lower.contains("host key verification failed")
        || (lower.contains("host key for") && lower.contains("has changed"))
    {
        return ConnectError::HostKeyChanged { target: target.to_string(), detail };
    }

    if lower.contains("permission denied")
        || lower.contains("authentication failed")
        || lower.contains("publickey")
        || lower.contains("no supported authentication")
    {
        return ConnectError::PermissionDenied { target: target.to_string(), detail };
    }

    if detail.is_empty() {
        ConnectError::Other(format!("SSH connection to {target} failed"))
    } else {
        ConnectError::Other(format!("SSH connection to {target} failed: {detail}"))
    }
}

/// Extract a `https://login.tailscale.com/...` check URL from SSH stderr.
fn extract_tailscale_url(stderr: &str) -> Option<String> {
    let marker = "https://login.tailscale.com/";
    let start = stderr.find(marker)?;
    let rest = &stderr[start..];
    // The URL ends at the first whitespace or closing punctuation.
    let end = rest
        .find(|c: char| c.is_whitespace() || c == ')' || c == '>' || c == '"' || c == '\'')
        .unwrap_or(rest.len());
    let url = rest[..end].trim().to_string();
    if url.len() > marker.len() { Some(url) } else { None }
}

/// Strip `user@` and `:port` from an SSH destination to get the bare host.
fn host_part(target: &str) -> &str {
    let after_at = target.rsplit('@').next().unwrap_or(target);
    after_at.split(':').next().unwrap_or(after_at)
}

/// Ensure a local SSH keypair exists; generate an ed25519 key if neither
/// `~/.ssh/id_ed25519` nor `~/.ssh/id_rsa` is present. Returns the private key
/// path that should be used.
pub fn ensure_local_key() -> Result<PathBuf> {
    let home = dirs::home_dir().context("locate home directory")?;
    let ssh_dir = home.join(".ssh");
    let ed = ssh_dir.join("id_ed25519");
    let rsa = ssh_dir.join("id_rsa");
    if ed.is_file() {
        return Ok(ed);
    }
    if rsa.is_file() {
        return Ok(rsa);
    }

    fs::create_dir_all(&ssh_dir).context("create ~/.ssh")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&ssh_dir, fs::Permissions::from_mode(0o700));
    }

    let status = Command::new("ssh-keygen")
        .args(["-t", "ed25519", "-N", "", "-f"])
        .arg(&ed)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("run ssh-keygen to generate ~/.ssh/id_ed25519")?;
    if !status.success() {
        bail!("ssh-keygen failed to generate {}", ed.display());
    }
    Ok(ed)
}

/// Remove a stale host key from `~/.ssh/known_hosts` (`ssh-keygen -R <host>`).
pub fn reset_host_key(target: &str) -> Result<()> {
    let host = host_part(target);
    let status = Command::new("ssh-keygen")
        .args(["-R", host])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("run ssh-keygen -R")?;
    if !status.success() {
        bail!("ssh-keygen -R {host} failed");
    }
    Ok(())
}

/// Single-quote a string for safe interpolation into a POSIX shell command.
fn sh_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Write a temporary askpass helper that prints the password from the
/// `PANE_SSH_PASS` environment variable (never written to disk).
#[cfg(unix)]
fn write_askpass_helper() -> Result<PathBuf> {
    let dir = dirs::runtime_dir()
        .or_else(dirs::cache_dir)
        .unwrap_or_else(std::env::temp_dir);
    let _ = fs::create_dir_all(&dir);
    let path = dir.join(format!("pane-askpass-{}.sh", std::process::id()));
    fs::write(&path, "#!/bin/sh\nprintf '%s\\n' \"$PANE_SSH_PASS\"\n").context("write askpass helper")?;
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).context("chmod askpass helper")?;
    Ok(path)
}

/// Windows askpass helper: a `.cmd` that echoes `%PANE_SSH_PASS%`.
#[cfg(windows)]
fn write_askpass_helper() -> Result<PathBuf> {
    let dir = dirs::cache_dir().unwrap_or_else(std::env::temp_dir);
    let _ = fs::create_dir_all(&dir);
    let path = dir.join(format!("pane-askpass-{}.cmd", std::process::id()));
    fs::write(&path, "@echo off\r\necho %PANE_SSH_PASS%\r\n").context("write askpass helper")?;
    Ok(path)
}

/// Install the local public key into the remote `~/.ssh/authorized_keys` using
/// the supplied password via `SSH_ASKPASS` (password never touches disk).
/// Duplicate entries are avoided with `grep -qxF`.
pub fn install_pubkey(target: &str, password: &str, ssh_opts: &[String]) -> Result<()> {
    let key = ensure_local_key()?;
    let pub_path = key.with_extension("pub");
    let pubkey = fs::read_to_string(&pub_path)
        .with_context(|| format!("read public key {}", pub_path.display()))?;
    let pubkey = pubkey.trim();
    if pubkey.is_empty() {
        bail!("public key {} is empty", pub_path.display());
    }
    // The remote is always Linux (pane-host), so POSIX shell commands are correct
    // even when the client runs on Windows.
    let q = sh_single_quote(pubkey);
    let remote_cmd = format!(
        "mkdir -p ~/.ssh && chmod 700 ~/.ssh && \
         touch ~/.ssh/authorized_keys && chmod 600 ~/.ssh/authorized_keys && \
         (grep -qxF {q} ~/.ssh/authorized_keys 2>/dev/null || printf '%s\\n' {q} >> ~/.ssh/authorized_keys)"
    );
    run_ssh_with_password(target, password, ssh_opts, &remote_cmd)
}

/// Unix: run `ssh` under `setsid` with `SSH_ASKPASS` so the password is supplied
/// without a controlling terminal and never stored on disk.
#[cfg(unix)]
fn run_ssh_with_password(target: &str, password: &str, ssh_opts: &[String], remote_cmd: &str) -> Result<()> {
    let askpass = write_askpass_helper()?;
    let mut cmd = Command::new("setsid");
    cmd.arg("-w").arg("ssh");
    cmd.args([
        "-T",
        "-o", "ConnectTimeout=10",
        "-o", "StrictHostKeyChecking=accept-new",
        "-o", "BatchMode=no",
        "-o", "NumberOfPasswordPrompts=1",
        "-o", "PreferredAuthentications=password,keyboard-interactive",
    ]);
    for opt in ssh_opts {
        cmd.args(["-o", opt]);
    }
    cmd.arg(target).arg(remote_cmd);
    cmd.env("SSH_ASKPASS", &askpass)
        .env("SSH_ASKPASS_REQUIRE", "force")
        .env("PANE_SSH_PASS", password)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let output = cmd.output().context("run ssh to install public key");
    let _ = fs::remove_file(&askpass);
    let output = output?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("failed to install public key on {target}: {}", stderr.trim());
    }
    Ok(())
}

/// Windows: run the built-in `ssh.exe` with `SSH_ASKPASS` (no `setsid`), hidden
/// behind `CREATE_NO_WINDOW`.
#[cfg(windows)]
fn run_ssh_with_password(target: &str, password: &str, ssh_opts: &[String], remote_cmd: &str) -> Result<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let askpass = write_askpass_helper()?;
    let mut cmd = Command::new("ssh");
    cmd.args([
        "-T",
        "-o", "ConnectTimeout=10",
        "-o", "StrictHostKeyChecking=accept-new",
        "-o", "BatchMode=no",
        "-o", "NumberOfPasswordPrompts=1",
        "-o", "PreferredAuthentications=password,keyboard-interactive",
    ]);
    for opt in ssh_opts {
        cmd.args(["-o", opt]);
    }
    cmd.arg(target).arg(remote_cmd);
    cmd.env("SSH_ASKPASS", &askpass)
        .env("SSH_ASKPASS_REQUIRE", "force")
        .env("PANE_SSH_PASS", password)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW);

    let output = cmd.output().context("run ssh to install public key");
    let _ = fs::remove_file(&askpass);
    let output = output?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("failed to install public key on {target}: {}", stderr.trim());
    }
    Ok(())
}

/// Prompt for a password on `/dev/tty` with echo disabled. Returns `None` when
/// no controlling terminal is available (e.g. detached) or input is empty.
#[cfg(unix)]
fn prompt_password_terminal(prompt: &str) -> Option<String> {
    use std::os::unix::io::AsRawFd;

    let tty = fs::OpenOptions::new().read(true).write(true).open("/dev/tty").ok()?;
    let fd = tty.as_raw_fd();

    let mut term: libc::termios = unsafe { std::mem::zeroed() };
    let have_term = unsafe { libc::tcgetattr(fd, &mut term) } == 0;
    let orig = term;
    if have_term {
        term.c_lflag &= !libc::ECHO;
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, &term) };
    }

    let mut w = &tty;
    let _ = write!(w, "{prompt}");
    let _ = w.flush();

    let mut line = String::new();
    let mut r = BufReader::new(&tty);
    let _ = r.read_line(&mut line);

    if have_term {
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, &orig) };
    }
    let _ = writeln!(w);

    let pw = line.trim_end_matches(['\r', '\n']).to_string();
    if pw.is_empty() { None } else { Some(pw) }
}

/// Windows: no echo-suppressed console read without extra crates; defer to the
/// GUI password overlay instead.
#[cfg(windows)]
fn prompt_password_terminal(_prompt: &str) -> Option<String> {
    None
}

/// Best-effort foreground onboarding run before the GUI detaches: ensure a local
/// key, verify connectivity, and (when a terminal is available) prompt for a
/// password to install the key. Never returns an error — any remaining failure
/// is surfaced by the GUI's connection overlay.
pub fn preflight(mode: &LaunchMode, trust_new_host: bool) {
    let LaunchMode::Ssh { target, ssh_opts, .. } = mode else {
        return;
    };

    let _ = ensure_local_key();
    let deploy_path = remote_deploy_path();

    match bootstrap_remote_host(target, ssh_opts, &deploy_path) {
        Ok(()) => {}
        Err(ConnectError::HostKeyChanged { .. }) => {
            if trust_new_host {
                let _ = reset_host_key(target);
                let _ = bootstrap_remote_host(target, ssh_opts, &deploy_path);
            } else {
                eprintln!(
                    "[pane] host key for {target} has changed; re-run with --trust-new-host \
                     or reset it from the GUI overlay"
                );
            }
        }
        Err(ConnectError::PermissionDenied { .. }) => {
            if let Some(pw) = prompt_password_terminal(&format!("Password for {target}: ")) {
                if install_pubkey(target, &pw, ssh_opts).is_ok() {
                    let _ = bootstrap_remote_host(target, ssh_opts, &deploy_path);
                }
            }
        }
        Err(ConnectError::TailscaleAuth { url, .. }) => {
            eprintln!();
            eprintln!("[pane] Tailscale SSH requires browser authentication.");
            eprintln!("[pane] Open this URL to approve the connection, then retry:");
            eprintln!("[pane]   {url}");
            eprintln!();
        }
        Err(ConnectError::Other(e)) => eprintln!("[pane] preflight: {e}"),
    }
}

fn build_command(mode: &LaunchMode, deployed_remote_bin: Option<&str>) -> Command {
    match mode {
        LaunchMode::Ssh { target, host_bin, ssh_opts } => {
            let mut cmd = ssh_base_command(target, ssh_opts);
            // Inject session-env for ScreenCast compatibility (Desktop Portal needs
            // XDG_SESSION_TYPE=wayland/x11 rather than tty which blocks granting).
            // $DBUS_SESSION_BUS_ADDRESS and other creds are inherited from the SSH
            // PAM session; we force WAYLAND_DISPLAY to ensure portal matches the user
            // desktop where the consent dialog is shown.
            let remote_bin = deployed_remote_bin.unwrap_or(host_bin.as_str());
            cmd.args([
                "env",
                "XDG_SESSION_TYPE=wayland",
                "WAYLAND_DISPLAY=wayland-1",
                remote_bin,
            ]);
            cmd
        }
        LaunchMode::Demo { host_bin_override } => {
            let bin = if let Some(custom) = host_bin_override {
                PathBuf::from(custom)
            } else {
                locate_local_host_bin()
            };
            Command::new(bin)
        }
    }
}

/// Prefer a sibling `pane-host` next to the running `pane` binary (works out
/// of the box with `cargo run --bin pane -- --demo`), falling back to `PATH`.
fn locate_local_host_bin() -> PathBuf {
    let exe_name = if cfg!(windows) { "pane-host.exe" } else { "pane-host" };
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join(exe_name);
        if sibling.is_file() {
            return sibling;
        }
    }
    PathBuf::from(exe_name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_host_binary_is_static_elf() {
        assert!(EMBEDDED_HOST_BIN.len() > 100_000, "embedded musl binary unexpectedly small");
        assert_eq!(&EMBEDDED_HOST_BIN[..4], b"\x7fELF", "embedded binary must be an ELF executable");
    }

    #[test]
    fn bootstrap_and_deploy_commands_match_expected() {
        let deploy_path = remote_deploy_path();
        let prefix = format!("$HOME/.cache/pane/pane-host-{}-", env!("CARGO_PKG_VERSION"));
        assert!(deploy_path.starts_with(&prefix));
        assert_eq!(deploy_path.len(), prefix.len() + 16);
        let cmd = remote_bootstrap_cmd(&deploy_path, 123_456, true);
        assert!(cmd.contains(&deploy_path));
        assert!(cmd.contains("123456"));
        assert!(cmd.contains(".tmp.$$"));
        assert!(cmd.contains("-ne"));
        assert!(cmd.contains("gzip -dc"));
        assert!(cmd.contains("pane-host upload truncated"));
        assert!(cmd.contains("chmod +x"));
        assert!(cmd.contains("-delete"));
        assert!(cmd.contains("readlink"), "must detect stale pane-host executables");
    }

    #[test]
    fn remote_bootstrap_cmd_replaces_truncated_binary_and_rejects_short_upload() {
        let base = std::env::temp_dir().join(format!("pane-bootstrap-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let cache = base.join(".cache/pane");
        std::fs::create_dir_all(&cache).unwrap();
        let deploy = cache.join("pane-host-test-0123456789abcdef");

        // Plant a truncated executable (like the 851,968-byte segfaulting file).
        std::fs::write(&deploy, b"short").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&deploy).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&deploy, perms).unwrap();
        }

        let full_payload = b"0123456789abcdef0123456789abcdef";
        let cmd = remote_bootstrap_cmd(&deploy.to_string_lossy(), full_payload.len(), false);

        // Short upload must fail cleanly and leave no `.tmp` behind.
        let mut short_child = Command::new("sh")
            .args(["-c", &cmd])
            .env("HOME", &base)
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        short_child.stdin.take().unwrap().write_all(b"partial").unwrap();
        let short_out = short_child.wait_with_output().unwrap();
        assert!(!short_out.status.success(), "short upload must fail");
        assert!(String::from_utf8_lossy(&short_out.stderr).contains("upload truncated"));
        assert!(!deploy.with_extension("tmp").exists());

        // Full upload must replace the truncated binary atomically.
        let mut ok_child = Command::new("sh")
            .args(["-c", &cmd])
            .env("HOME", &base)
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        ok_child.stdin.take().unwrap().write_all(full_payload).unwrap();
        let ok_out = ok_child.wait_with_output().unwrap();
        assert!(ok_out.status.success(), "full upload failed: {}", String::from_utf8_lossy(&ok_out.stderr));
        assert_eq!(std::fs::read(&deploy).unwrap(), full_payload);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn build_command_respects_custom_vs_deployed_host_bin() {
        let mode = LaunchMode::Ssh {
            target: "dev@example.com".into(),
            host_bin: "/opt/bin/pane-host".into(),
            ssh_opts: vec!["Port=2222".into()],
        };
        let custom = build_command(&mode, None);
        let args: Vec<_> = custom.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(args.last().map(String::as_str), Some("/opt/bin/pane-host"));
        assert!(args.contains(&"Port=2222".to_string()));

        let deploy_path = remote_deploy_path();
        let deployed = build_command(&mode, Some(&deploy_path));
        let args2: Vec<_> = deployed.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(args2.last().map(String::as_str), Some(deploy_path.as_str()));
    }

    #[test]
    fn ssh_base_command_uses_accept_new_and_batch_mode() {
        let cmd = ssh_base_command("user@host", &[]);
        let args: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(args.windows(2).any(|w| w == ["-o", "StrictHostKeyChecking=accept-new"]));
        assert!(args.windows(2).any(|w| w == ["-o", "BatchMode=yes"]));
    }

    #[test]
    fn classifies_host_key_change() {
        let err = classify_ssh_failure(
            "u@h",
            "@@@ WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED! @@@\nHost key verification failed.",
        );
        assert!(matches!(err, ConnectError::HostKeyChanged { .. }));
    }

    #[test]
    fn classifies_permission_denied() {
        let err = classify_ssh_failure("u@h", "u@h: Permission denied (publickey,password).");
        assert!(matches!(err, ConnectError::PermissionDenied { .. }));
    }

    #[test]
    fn classifies_other_errors() {
        let err = classify_ssh_failure("u@h", "ssh: Could not resolve hostname h: Name or service not known");
        assert!(matches!(err, ConnectError::Other(_)));
    }

    #[test]
    fn classifies_tailscale_auth_url() {
        let stderr = "# Tailscale SSH requires an additional check.\n\
                      To authenticate, visit: https://login.tailscale.com/a/abc123def\n";
        let err = classify_ssh_failure("u@h", stderr);
        match err {
            ConnectError::TailscaleAuth { url, .. } => {
                assert_eq!(url, "https://login.tailscale.com/a/abc123def");
            }
            other => panic!("expected TailscaleAuth, got {other:?}"),
        }
    }

    #[test]
    fn extracts_tailscale_url_trimmed() {
        assert_eq!(
            extract_tailscale_url("visit: https://login.tailscale.com/a/xyz).").as_deref(),
            Some("https://login.tailscale.com/a/xyz")
        );
        assert_eq!(extract_tailscale_url("no url here"), None);
    }

    #[test]
    fn host_part_strips_user_and_port() {
        assert_eq!(host_part("user@example.com"), "example.com");
        assert_eq!(host_part("user@example.com:2222"), "example.com");
        assert_eq!(host_part("example.com"), "example.com");
    }

    #[test]
    fn single_quote_escapes_embedded_quotes() {
        assert_eq!(sh_single_quote("abc"), "'abc'");
        assert_eq!(sh_single_quote("a'b"), "'a'\\''b'");
    }
}
