use std::path::Path;

use anstream::println;

use crate::RmArgs;
use crate::docker_client::DockerClient;
use crate::theme;

pub async fn run_rm(args: RmArgs, speck_home: &Path) -> anyhow::Result<()> {
    let sock_path = speck_home.join("speck.sock");
    let client = DockerClient::new(&sock_path);

    client
        .delete(&format!("/containers/{}", args.container))
        .await?;

    println!(
        "Container {} {}",
        args.container,
        theme::paint("removed", theme::GREEN, theme::stdout_color())
    );

    Ok(())
}
