use std::path::Path;

use anstream::println;

use crate::docker_client::DockerClient;
use crate::theme;

pub async fn run_stop(container: &str, speck_home: &Path) -> anyhow::Result<()> {
    let sock_path = speck_home.join("speck.sock");
    let client = DockerClient::new(&sock_path);

    client
        .post_empty(&format!("/containers/{}/stop", container))
        .await?;

    println!(
        "Container {} {}",
        container,
        theme::paint("stopped", theme::GREEN, theme::stdout_color())
    );

    Ok(())
}
