use anyhow::{anyhow, Context, Result};
use rvt_protocol::{BrokerRequest, BrokerResponse, HostRequest, HostResponse};
use rvt_win32::CurrentUserSecurity;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};

pub fn create_secure_pipe_server(pipe_name: &str, first_instance: bool) -> Result<NamedPipeServer> {
    let sec = CurrentUserSecurity::new()?;
    let mut sa = sec.security_attributes();

    let mut opts = ServerOptions::new();
    opts.first_pipe_instance(first_instance)
        .reject_remote_clients(true)
        .in_buffer_size(256 * 1024)
        .out_buffer_size(256 * 1024);

    let server = unsafe {
        opts.create_with_security_attributes_raw(pipe_name, &mut sa as *mut _ as *mut std::ffi::c_void)
    }
    .with_context(|| format!("failed to create named pipe '{pipe_name}'"))?;

    Ok(server)
}

async fn send_pipe_rpc<Req, Resp>(pipe_name: &str, req: &Req, timeout: Duration) -> Result<Resp>
where
    Req: serde::Serialize,
    Resp: serde::de::DeserializeOwned,
{
    let deadline = tokio::time::Instant::now() + timeout;
    let client = loop {
        match ClientOptions::new().open(pipe_name) {
            Ok(c) => break c,
            Err(e) if e.raw_os_error() == Some(231) => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(anyhow!("named pipe '{pipe_name}' busy timeout"));
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(e) => {
                return Err(anyhow!("failed to connect to pipe '{pipe_name}': {e}"));
            }
        }
    };

    let (read_half, mut write_half) = tokio::io::split(client);
    let mut payload = serde_json::to_string(req)?;
    payload.push('\n');

    tokio::time::timeout(timeout, async {
        write_half.write_all(payload.as_bytes()).await?;
        write_half.flush().await?;
        let mut reader = BufReader::new(read_half);
        let mut line = String::new();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            return Err(anyhow!("pipe '{pipe_name}' closed before sending response"));
        }
        let resp: Resp = serde_json::from_str(&line)
            .with_context(|| format!("invalid JSON from '{pipe_name}': {line}"))?;
        Ok(resp)
    })
    .await
    .map_err(|_| anyhow!("timeout waiting for response from '{pipe_name}'"))?
}

pub async fn send_broker_request(
    broker_pipe: &str,
    req: &BrokerRequest,
    timeout: Duration,
) -> Result<BrokerResponse> {
    send_pipe_rpc(broker_pipe, req, timeout).await
}

pub async fn send_host_request(
    host_pipe: &str,
    req: &HostRequest,
    timeout: Duration,
) -> Result<HostResponse> {
    send_pipe_rpc(host_pipe, req, timeout).await
}
