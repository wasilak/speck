use std::io::IsTerminal;
use std::path::Path;

use serde_json::json;

use crate::ExecArgs;
use crate::docker_client::DockerClient;

pub async fn run_exec(args: ExecArgs, speck_home: &Path) -> anyhow::Result<i32> {
    let sock_path = speck_home.join("speck.sock");
    let client = DockerClient::new(&sock_path);
    let attach_stdin = args.interactive;

    let exec_body = json!({
        "Cmd": args.cmd,
        "AttachStdin": attach_stdin,
        "AttachStdout": true,
        "AttachStderr": true,
        "Tty": args.tty,
    });

    let exec_resp = client
        .post_json(&format!("/containers/{}/exec", args.container), &exec_body)
        .await?;
    let exec_id = exec_resp["Id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing exec ID"))?
        .to_string();

    let start_body = json!({
        "Detach": false,
        "Tty": args.tty,
    });

    let _raw_mode = if args.tty && attach_stdin && std::io::stdin().is_terminal() {
        Some(super::run::RawModeGuard::enable()?)
    } else {
        None
    };
    let start_path = if attach_stdin {
        format!("/exec/{exec_id}/start?detachKeys=ctrl-p%2Cctrl-q")
    } else {
        format!("/exec/{exec_id}/start")
    };
    let stream = client.post_upgrade(&start_path, &start_body).await?;
    super::run::stream_upgraded(stream, args.tty, attach_stdin, None).await?;

    let inspect = client.get(&format!("/exec/{exec_id}/json")).await?;
    let status = inspect["ExitCode"]
        .as_i64()
        .ok_or_else(|| anyhow::anyhow!("Docker exec inspect response is missing ExitCode"))?;
    Ok(i32::try_from(status)?)
}
