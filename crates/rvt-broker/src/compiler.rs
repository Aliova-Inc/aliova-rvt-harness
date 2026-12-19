use anyhow::{anyhow, Context, Result};
use rvt_protocol::{CompileRequest, CompileResponse};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

struct RunningRvtc {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

pub struct CompileServerClient {
    exe_path: PathBuf,
    inner: Mutex<Option<RunningRvtc>>,
}

impl CompileServerClient {
    pub fn new(exe_path: PathBuf) -> Self {
        Self {
            exe_path,
            inner: Mutex::new(None),
        }
    }

    pub fn exe_path(&self) -> &Path {
        &self.exe_path
    }

    async fn ensure_started<'a>(
        &self,
        guard: &'a mut Option<RunningRvtc>,
    ) -> Result<&'a mut RunningRvtc> {
        let needs_restart = match guard {
            None => true,
            Some(proc) => matches!(proc.child.try_wait(), Ok(Some(_))),
        };

        if needs_restart {
            if !self.exe_path.exists() {
                return Err(anyhow!(
                    "rvtc compile server not found at {}",
                    self.exe_path.display()
                ));
            }
            let mut cmd = Command::new(&self.exe_path);
            cmd.stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            #[cfg(windows)]
            {
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                cmd.creation_flags(CREATE_NO_WINDOW);
            }
            let mut child = cmd
                .spawn()
                .with_context(|| format!("failed to spawn {}", self.exe_path.display()))?;
            let stdin = child.stdin.take().ok_or_else(|| anyhow!("missing stdin"))?;
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| anyhow!("missing stdout"))?;
            *guard = Some(RunningRvtc {
                child,
                stdin,
                stdout: BufReader::new(stdout),
            });
        }
        Ok(guard.as_mut().unwrap())
    }

    pub async fn ping(&self) -> Result<bool> {
        let mut guard = self.inner.lock().await;
        let proc = self.ensure_started(&mut guard).await?;
        let line = "{\"op\":\"ping\"}\n";
        proc.stdin.write_all(line.as_bytes()).await?;
        proc.stdin.flush().await?;
        let mut resp_line = String::new();
        let n = proc.stdout.read_line(&mut resp_line).await?;
        if n == 0 {
            *guard = None;
            return Err(anyhow!("rvtc closed stdout unexpectedly"));
        }
        let v: serde_json::Value = serde_json::from_str(&resp_line)?;
        Ok(v.get("pong").and_then(|x| x.as_bool()).unwrap_or(false))
    }

    pub async fn compile(&self, req: &CompileRequest) -> Result<CompileResponse> {
        let mut guard = self.inner.lock().await;
        let proc = self.ensure_started(&mut guard).await?;

        let mut payload = serde_json::to_string(req)?;
        payload.push('\n');
        proc.stdin.write_all(payload.as_bytes()).await?;
        proc.stdin.flush().await?;

        let mut resp_line = String::new();
        let n = proc.stdout.read_line(&mut resp_line).await?;
        if n == 0 {
            *guard = None;
            return Err(anyhow!("rvtc terminated while compiling"));
        }
        let resp: CompileResponse = serde_json::from_str(&resp_line)
            .with_context(|| format!("invalid rvtc JSON response: {resp_line}"))?;
        Ok(resp)
    }

    pub async fn shutdown(&self) {
        let mut guard = self.inner.lock().await;
        if let Some(mut proc) = guard.take() {
            let _ = proc.stdin.write_all(b"{\"op\":\"shutdown\"}\n").await;
            let _ = proc.stdin.flush().await;
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                proc.child.wait(),
            )
            .await;
            let _ = proc.child.kill().await;
        }
    }
}
